// SPDX-License-Identifier: AGPL-3.0-only
//! `akortd design-mcp`: the read-only tools of `akort-design` for one workspace, over stdio.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use akort_design::ir::{
    BlurLook, CodeConnectEntry, CompiledFigArtifact, McpToolResult, VerifyDesignParams,
};
use akort_design::mcp::serve_stdio;
use akort_design::traits::DesignService;
use akort_design::{DesignEngine, DesignError, DesignResult, ThemeOverlay, ViewportSpec};
use akort_design_host::{
    Companions, DesignHostError, DesignStage, StageMode, capture, scratch_outside,
};

use crate::design::source::RootedFs;

mod failure;
mod project;
#[cfg(all(test, unix))]
mod tests;

use failure::Failure;
use project::StagedProject;

/// The `akortd` argument that starts this server.
pub const SUBCOMMAND: &str = "design-mcp";
pub const ROOT_FLAG: &str = "--root";

/// Nested auto-layout overflows the default 2 MiB, and an overflow aborts the process.
const STACK_BYTES: usize = 64 * 1024 * 1024;

/// Runs the server until stdin ends; stdout carries only the protocol.
pub fn main(args: impl Iterator<Item = OsString>) -> ExitCode {
    let root = match parse_root(args) {
        Ok(root) => root,
        Err(message) => {
            eprintln!(
                "akortd {SUBCOMMAND}: {message}\nusage: akortd {SUBCOMMAND} {ROOT_FLAG} <absolute workspace folder>"
            );
            return ExitCode::from(2);
        }
    };
    let service = match WorkspaceDesignService::open(&root) {
        Ok(service) => service,
        Err(error) => {
            eprintln!("akortd {SUBCOMMAND}: {}: {error}", error.code());
            return ExitCode::FAILURE;
        }
    };
    match service.serve(std::io::stdin().lock(), std::io::stdout().lock()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("akortd {SUBCOMMAND}: the connection failed: {error}");
            ExitCode::FAILURE
        }
    }
}

fn parse_root(mut args: impl Iterator<Item = OsString>) -> Result<PathBuf, String> {
    let mut root = None;
    while let Some(arg) = args.next() {
        if arg != ROOT_FLAG {
            return Err(format!("unknown argument {arg:?}"));
        }
        let value = args
            .next()
            .ok_or_else(|| format!("{ROOT_FLAG} needs a folder"))?;
        if root.replace(PathBuf::from(value)).is_some() {
            return Err(format!("{ROOT_FLAG} is given twice"));
        }
    }
    let root = root.ok_or_else(|| format!("{ROOT_FLAG} is missing"))?;
    if !root.is_absolute() {
        return Err(format!("{ROOT_FLAG} {root:?} is not an absolute path"));
    }
    Ok(root)
}

/// Answers each call from a private copy of the files the design uses; never writes to the workspace.
pub struct WorkspaceDesignService {
    root: PathBuf,
    scratch: PathBuf,
}

impl WorkspaceDesignService {
    /// Fails if `root` cannot be read safely, or if private copies would lie inside it.
    pub fn open(root: &Path) -> Result<Self, DesignHostError> {
        if cfg!(not(unix)) {
            return Err(DesignError::UnsupportedPlatformJail.into());
        }
        RootedFs::open(root)?;
        Ok(Self {
            root: root.to_owned(),
            scratch: scratch_outside(Some(root))?,
        })
    }

    pub fn serve(&self, reader: impl BufRead, writer: impl Write) -> std::io::Result<()> {
        serve_stdio(self, reader, writer)
    }

    /// `ask` gets the engine on the private copy, and the names that the asked files have there.
    fn call<T: Send>(
        &self,
        tool: &str,
        file: &str,
        with: Companions<'_>,
        ask: impl FnOnce(&DesignEngine, &StagedProject) -> DesignResult<T> + Send,
    ) -> Result<T, Failure> {
        on_design_thread(|| {
            let workspace = RootedFs::open(&self.root)?;
            let captured = capture(&workspace, file, with).map_err(Failure::of_capture)?;
            let stage = DesignStage::open(&captured.bundle, StageMode::Raw, &self.scratch)?;
            for note in stage.notes() {
                tracing::warn!(tool, file, code = %note.code, "{}", note.message);
            }
            let project = StagedProject::new(file, captured, stage.notes().to_vec())?;
            ask(stage.engine(), &project)
                .map_err(|error| Failure::of_engine(tool, &error).in_project(project.folder()))
        })
    }

    /// Turns a failure into the answer here, because only an answer keeps every code and message.
    fn answer(
        &self,
        tool: &str,
        file: &str,
        with: Companions<'_>,
        ask: impl FnOnce(&DesignEngine, &StagedProject) -> DesignResult<McpToolResult> + Send,
    ) -> DesignResult<McpToolResult> {
        let answer = self.call(tool, file, with, |engine, project| {
            project.in_workspace(ask(engine, project)?)
        });
        Ok(answer.unwrap_or_else(Failure::into_answer))
    }
}

impl DesignService for WorkspaceDesignService {
    fn compile_to_fig(
        &self,
        file: &str,
        _overlay: Option<&ThemeOverlay>,
        _viewport: Option<&ViewportSpec>,
    ) -> DesignResult<CompiledFigArtifact> {
        Err(DesignError::UnsupportedFeature(format!(
            "akortd {SUBCOMMAND} is read-only and does not compile `{file}` to a .fig"
        )))
    }

    fn get_metadata(
        &self,
        file: &str,
        node_id: Option<&str>,
        max_depth: Option<u32>,
    ) -> DesignResult<McpToolResult> {
        self.answer(
            "get_metadata",
            file,
            Companions::default(),
            |engine, project| engine.get_metadata(project.entry(), node_id, max_depth),
        )
    }

    fn get_design_context(
        &self,
        file: &str,
        node_id: &str,
        client_frameworks: Option<&str>,
        client_languages: Option<&str>,
        overlay: Option<&ThemeOverlay>,
        viewport: Option<&ViewportSpec>,
    ) -> DesignResult<McpToolResult> {
        self.answer(
            "get_design_context",
            file,
            theme_of(overlay),
            |engine, project| {
                engine.get_design_context(
                    project.entry(),
                    node_id,
                    client_frameworks,
                    client_languages,
                    project.overlay(overlay).as_ref(),
                    viewport,
                )
            },
        )
    }

    fn get_variable_defs(
        &self,
        file: &str,
        node_id: Option<&str>,
        overlay: Option<&ThemeOverlay>,
        format: Option<&str>,
    ) -> DesignResult<McpToolResult> {
        self.answer(
            "get_variable_defs",
            file,
            theme_of(overlay),
            |engine, project| {
                engine.get_variable_defs(
                    project.entry(),
                    node_id,
                    project.overlay(overlay).as_ref(),
                    format,
                )
            },
        )
    }

    fn get_screenshot(
        &self,
        file: &str,
        node_id: Option<&str>,
        scale: Option<f32>,
        max_edge: Option<u32>,
        overlay: Option<&ThemeOverlay>,
        viewport: Option<&ViewportSpec>,
        look: BlurLook,
    ) -> DesignResult<McpToolResult> {
        self.answer(
            "get_screenshot",
            file,
            theme_of(overlay),
            |engine, project| {
                engine.get_screenshot(
                    project.entry(),
                    node_id,
                    scale,
                    max_edge,
                    project.overlay(overlay).as_ref(),
                    viewport,
                    look,
                )
            },
        )
    }

    fn get_code_connect_map(
        &self,
        file: &str,
        node_ids: Option<&[String]>,
    ) -> DesignResult<BTreeMap<String, CodeConnectEntry>> {
        self.get_code_connect_map_with_limit(file, node_ids)
            .map(|(map, _)| map)
    }

    fn get_code_connect_map_with_limit(
        &self,
        file: &str,
        node_ids: Option<&[String]>,
    ) -> DesignResult<(BTreeMap<String, CodeConnectEntry>, Option<usize>)> {
        self.call(
            "get_code_connect_map",
            file,
            Companions::default(),
            |engine, project| engine.get_code_connect_map_with_limit(project.entry(), node_ids),
        )
        .map_err(Failure::into_error)
    }

    fn verify_design(
        &self,
        file: &str,
        params: &VerifyDesignParams,
    ) -> DesignResult<McpToolResult> {
        let compare = match params {
            VerifyDesignParams::DiffPixels { target: path, .. }
            | VerifyDesignParams::DiffDesign { base: path, .. } => Some(path.as_str()),
            VerifyDesignParams::Lint { .. } | VerifyDesignParams::Overlaps { .. } => None,
        };
        let with = Companions {
            theme: None,
            compare,
        };
        self.answer("verify_design", file, with, |engine, project| {
            engine.verify_design(project.entry(), &project.params(params))
        })
    }
}

fn theme_of(overlay: Option<&ThemeOverlay>) -> Companions<'_> {
    Companions {
        theme: overlay.and_then(|overlay| overlay.theme_file.as_deref()),
        compare: None,
    }
}

/// A panic ends only this call; its message goes to stderr through the panic hook.
fn on_design_thread<T: Send>(
    job: impl FnOnce() -> Result<T, Failure> + Send,
) -> Result<T, Failure> {
    std::thread::scope(|scope| {
        let worker = std::thread::Builder::new()
            .name("akort-design".to_owned())
            .stack_size(STACK_BYTES)
            .spawn_scoped(scope, job)
            .map_err(DesignError::Io)?;
        worker.join().unwrap_or_else(|_| {
            tracing::error!("a design call panicked");
            Err(
                DesignError::Internal("the design engine panicked on this design".to_owned())
                    .into(),
            )
        })
    })
}
