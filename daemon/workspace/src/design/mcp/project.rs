// SPDX-License-Identifier: AGPL-3.0-only
use akort_design::ir::{
    CapabilityDiagnostic, LintIssue, McpContentBlock, McpStructuredContent, McpToolResult,
    VerifyDesignParams,
};
use akort_design::{DesignError, DesignResult, ThemeOverlay};
use akort_design_host::CapturedDesign;

/// Maps between the names of the workspace and those of the private copy, whose root is the design project.
pub(super) struct StagedProject {
    /// What a staged path lacks to be a workspace path: `""`, or a folder with its slash.
    prefix: String,
    captured: CapturedDesign,
    notes: Vec<CapabilityDiagnostic>,
}

impl StagedProject {
    pub(super) fn new(
        file: &str,
        captured: CapturedDesign,
        notes: Vec<CapabilityDiagnostic>,
    ) -> DesignResult<Self> {
        let entry = captured.bundle.entry();
        let prefix = file
            .strip_suffix(entry)
            .ok_or_else(|| DesignError::Internal(format!("`{file}` was captured as `{entry}`")))?;
        Ok(Self {
            prefix: prefix.to_owned(),
            captured,
            notes,
        })
    }

    pub(super) fn entry(&self) -> &str {
        self.captured.bundle.entry()
    }

    /// The project folder, unless it is the workspace itself.
    pub(super) fn folder(&self) -> Option<&str> {
        self.prefix.strip_suffix('/')
    }

    pub(super) fn overlay(&self, asked: Option<&ThemeOverlay>) -> Option<ThemeOverlay> {
        asked.map(|asked| ThemeOverlay {
            theme_file: self.captured.theme.clone(),
            ..asked.clone()
        })
    }

    pub(super) fn params(&self, asked: &VerifyDesignParams) -> VerifyDesignParams {
        let mut params = asked.clone();
        if let (
            VerifyDesignParams::DiffPixels { target: path, .. }
            | VerifyDesignParams::DiffDesign { base: path, .. },
            Some(staged),
        ) = (&mut params, &self.captured.compare)
        {
            path.clone_from(staged);
        }
        params
    }

    /// The same answer with workspace paths, and with what the stage had to say about the design.
    pub(super) fn in_workspace(&self, answer: McpToolResult) -> DesignResult<McpToolResult> {
        if answer.is_error() || (self.prefix.is_empty() && self.notes.is_empty()) {
            return Ok(answer);
        }
        let Some((McpContentBlock::Text { text }, blocks)) = answer.content().split_first() else {
            return Err(DesignError::Internal(
                "the design engine answered without a text".to_owned(),
            ));
        };
        let mut content = answer.structured_content().clone();
        let staged = summary_head(&content);
        self.rename(&mut content);
        let text = match (staged, summary_head(&content)) {
            (Some(staged), Some(asked)) => match text.strip_prefix(&staged) {
                Some(rest) => format!("{asked}{rest}"),
                None => text.clone(),
            },
            _ => text.clone(),
        };
        let renamed = McpToolResult::ok_with_blocks(text, blocks.to_vec(), content);
        Ok(match answer.response_limit_bytes() {
            Some(limit) => renamed.with_response_limit_bytes(limit),
            None => renamed,
        })
    }

    /// Changes the fields that hold a path, and no others: a node id may look like one.
    fn rename(&self, content: &mut McpStructuredContent) {
        match content {
            McpStructuredContent::VerifyLint(lint) => {
                self.rename_path(&mut lint.file);
                self.rename_issues(&mut lint.issues);
            }
            McpStructuredContent::VerifyLintMatrix(matrix) => {
                self.rename_path(&mut matrix.file);
                for lint in matrix
                    .cells
                    .iter_mut()
                    .filter_map(|cell| cell.lint.as_mut())
                {
                    self.rename_issues(&mut lint.issues);
                }
            }
            McpStructuredContent::VerifyOverlaps(overlaps) => self.rename_path(&mut overlaps.file),
            McpStructuredContent::VerifyOverlapsMatrix(matrix) => {
                self.rename_path(&mut matrix.file);
            }
            McpStructuredContent::VerifyDiffPixels(diff) => {
                self.rename_path(&mut diff.file);
                self.rename_path(&mut diff.target);
                diff.compiled_fig_path
                    .iter_mut()
                    .for_each(|path| self.rename_path(path));
                diff.diagnostics.extend_from_slice(&self.notes);
            }
            McpStructuredContent::VerifyDiffDesign(diff) => {
                self.rename_path(&mut diff.base);
                self.rename_path(&mut diff.head);
                diff.diagnostics.extend_from_slice(&self.notes);
            }
            McpStructuredContent::Screenshot(shot) => {
                self.rename_path(&mut shot.file);
                shot.compiled_fig_path
                    .iter_mut()
                    .for_each(|path| self.rename_path(path));
                shot.diagnostics.extend_from_slice(&self.notes);
            }
            McpStructuredContent::Metadata(metadata) => self.rename_path(&mut metadata.file),
            McpStructuredContent::Empty(_)
            | McpStructuredContent::Error(_)
            | McpStructuredContent::DesignContext(_)
            | McpStructuredContent::VariableDefs(_)
            | McpStructuredContent::CodeConnectMap(_)
            | McpStructuredContent::Custom(_) => {}
        }
    }

    fn rename_issues(&self, issues: &mut [LintIssue]) {
        for path in issues.iter_mut().filter_map(|issue| issue.file.as_mut()) {
            self.rename_path(path);
        }
    }

    fn rename_path(&self, path: &mut String) {
        if self.captured.bundle.files().contains_key(path.as_str()) {
            path.insert_str(0, &self.prefix);
        }
    }
}

/// How the crate starts the summary of `content`, up to its last path; `None` if it names no file there.
fn summary_head(content: &McpStructuredContent) -> Option<String> {
    Some(match content {
        McpStructuredContent::VerifyLint(lint) => format!("Lint `{}`: ", lint.file),
        McpStructuredContent::VerifyLintMatrix(matrix) => {
            format!("Lint matrix sweep on `{}` (", matrix.file)
        }
        McpStructuredContent::VerifyOverlaps(overlaps) => {
            format!("Overlaps in `{}`: ", overlaps.file)
        }
        McpStructuredContent::VerifyOverlapsMatrix(matrix) => {
            format!("Overlap sweep on `{}` (", matrix.file)
        }
        McpStructuredContent::VerifyDiffPixels(diff) => {
            format!("Pixel diff `{}` vs `{}` (", diff.file, diff.target)
        }
        McpStructuredContent::VerifyDiffDesign(diff) => {
            format!("Design diff `{}` -> `{}`: ", diff.base, diff.head)
        }
        McpStructuredContent::Screenshot(shot) if shot.node_id.is_none() => {
            format!("Screenshot of `{}` (", shot.file)
        }
        _ => return None,
    })
}
