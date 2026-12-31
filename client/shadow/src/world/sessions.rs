use super::*;

impl World {
    /// Registers `(interest_id, generation)` atomically at head, replaying from `after_cursor` when still retained.
    pub fn subscribe(&mut self, session_id: u64, request: v1::SubscribeRequest) {
        let head = self.head;
        let epoch_ok = request
            .stream_epoch
            .as_deref()
            .is_none_or(|e| e == self.epoch);
        let Some(session) = self.sessions.iter_mut().find(|s| s.id == session_id) else {
            return;
        };
        if session
            .interests
            .get(&request.interest_id)
            .is_some_and(|i| i.generation >= request.generation)
        {
            return;
        }
        let target = request.target.clone().unwrap_or_default();
        let env_ok = target.environment_id.is_empty() || target.environment_id == self.env_id;
        if !env_ok {
            let _ = session.tx.try_send(Ok(frame_gap(
                &request.interest_id,
                request.generation,
                0,
                head,
                "unknown_environment",
            )));
            return;
        }
        let collection = Collection::from_wire(&request.collection).unwrap_or(Collection::All);
        let interest = SessionInterest {
            generation: request.generation,
            collection,
            project_id: target.project_id.clone().filter(|p| !p.is_empty()),
            mission_id: target.mission_id.clone(),
            thread_id: target.thread_id.clone(),
            overflow_from: None,
            last_sent: head,
        };
        let replay_from = request
            .after_cursor
            .filter(|after| epoch_ok && *after >= self.log_floor && *after <= head);
        let mut frames = Vec::new();
        frames.push(v1::ServerFrame {
            frame: Some(Frame::Ready(v1::SubscribeReady {
                interest_id: request.interest_id.clone(),
                generation: request.generation,
                snapshot_cursor: replay_from.unwrap_or(head),
                stream_epoch: self.epoch.clone(),
            })),
        });
        if let Some(after) = replay_from {
            for logged in self.log.iter().filter(|l| l.cursor > after) {
                if interest.matches(&logged.scope) {
                    frames.push(v1::ServerFrame {
                        frame: Some(Frame::Delta(v1::DeltaFrame {
                            cursor: logged.cursor,
                            interest_id: request.interest_id.clone(),
                            generation: request.generation,
                            event: Some(logged.event.clone()),
                        })),
                    });
                }
            }
        }
        frames.push(v1::ServerFrame {
            frame: Some(Frame::CaughtUp(v1::CaughtUpFrame {
                interest_id: request.interest_id.clone(),
                generation: request.generation,
                cursor: head,
            })),
        });
        let mut overflow = None;
        for frame in frames {
            if overflow.is_some() {
                break;
            }
            if session.tx.try_send(Ok(frame)).is_err() {
                overflow = Some(replay_from.unwrap_or(head));
            }
        }
        let mut interest = interest;
        interest.overflow_from = overflow;
        session.interests.insert(request.interest_id, interest);
    }

    pub fn close_interest(&mut self, session_id: u64, close: &v1::Close) {
        if let Some(session) = self.sessions.iter_mut().find(|s| s.id == session_id)
            && session
                .interests
                .get(&close.interest_id)
                .is_some_and(|i| i.generation == close.generation)
        {
            session.interests.remove(&close.interest_id);
        }
    }

    /// Ends every client stream with a transport error, as when the client-to-host link drops.
    pub fn disconnect_clients(&mut self) {
        for session in self.sessions.drain(..) {
            let _ = session
                .tx
                .try_send(Err(ClientError::Transport("host link lost".into())));
        }
    }

    pub fn resolve_window(&self, window: Option<&v1::Window>) -> Result<u64, ClientError> {
        let Some(window) = window else {
            return Ok(self.head);
        };
        if let Some(target) = &window.target
            && !target.environment_id.is_empty()
            && target.environment_id != self.env_id
        {
            return Err(ClientError::NotFound(format!(
                "environment {}",
                target.environment_id
            )));
        }
        match &window.at {
            Some(at) if at.cursor > 0 => {
                if !at.stream_epoch.is_empty() && at.stream_epoch != self.epoch {
                    return Err(ClientError::InvalidPageCut(format!(
                        "stream epoch {} replaced by {}",
                        at.stream_epoch, self.epoch
                    )));
                }
                if at.cursor > self.head {
                    return Err(ClientError::InvalidArgument(format!(
                        "cursor {} is ahead of head {}",
                        at.cursor, self.head
                    )));
                }
                if at.cursor < self.log_floor {
                    return Err(ClientError::InvalidPageCut(format!(
                        "cursor {} expired",
                        at.cursor
                    )));
                }
                Ok(at.cursor)
            }
            _ => Ok(self.head),
        }
    }

    /// Bounded keyset page with an opaque token bound to scope, cut, direction and last sort key.
    pub fn page<T: Message + Clone>(
        &self,
        scope: &str,
        window: Option<&v1::Window>,
        rows: Vec<Row<T>>,
    ) -> Result<Paged<T>, ClientError> {
        let default_window = v1::Window::default();
        let w = window.unwrap_or(&default_window);
        let filter = w.filter.to_lowercase();
        let mut rows: Vec<Row<T>> = rows
            .into_iter()
            .filter(|row| filter.is_empty() || row.key.to_lowercase().contains(&filter))
            .collect();
        rows.sort_by(|a, b| a.key.cmp(&b.key).then_with(|| a.id.cmp(&b.id)));
        let page = w.page.clone().unwrap_or_default();
        let size = match page.page_size {
            0 => DEFAULT_PAGE,
            n => n.min(MAX_PAGE),
        } as usize;
        let bound_scope = format!("{scope}|{filter}");
        let scope_hash = staging::digest(bound_scope.as_bytes());
        let scope_hash = &scope_hash[scope_hash.len() - 12..];
        let requested_direction = super::super::lists::window_direction(window)?;
        let (cut, direction, last) = if page.page_token.is_empty() {
            (self.resolve_window(window)?, requested_direction, None)
        } else {
            let parts: Vec<&str> = page.page_token.splitn(4, '.').collect();
            let [hash, cut, dir, last] = parts.as_slice() else {
                return Err(ClientError::InvalidArgument("malformed page token".into()));
            };
            if *hash != scope_hash {
                return Err(ClientError::InvalidArgument(
                    "page token belongs to another query".into(),
                ));
            }
            let cut: u64 = cut
                .parse()
                .map_err(|_| ClientError::InvalidArgument("malformed page token".into()))?;
            if cut < self.log_floor {
                return Err(ClientError::InvalidPageCut("page token expired".into()));
            }
            let direction = if *dir == "b" {
                v1::Direction::Backward
            } else {
                v1::Direction::Forward
            };
            (cut, direction, Some((*last).to_owned()))
        };
        let total = rows.len() as u64;
        let (start, end, has_more, forward) = match direction {
            v1::Direction::Backward => {
                let end = last.map_or(rows.len(), |last| {
                    rows.partition_point(|row| row.key < last)
                });
                let start = end.saturating_sub(size);
                (start, end, start > 0, false)
            }
            v1::Direction::Forward => {
                let start = last.map_or(0, |last| rows.partition_point(|row| row.key <= last));
                let end = (start + size).min(rows.len());
                (start, end, end < rows.len(), true)
            }
        };
        let mut selected: Vec<Row<T>> = rows.drain(start..end).collect();
        let mut bytes = 0usize;
        let mut keep = selected.len();
        for (index, row) in selected.iter().enumerate() {
            bytes += row.item.encoded_len();
            if bytes > PAGE_BYTES && index > 0 {
                keep = index;
                break;
            }
        }
        let truncated = keep < selected.len();
        if truncated {
            if forward {
                selected.truncate(keep);
            } else {
                selected.drain(..selected.len() - keep);
            }
        }
        let has_more = has_more || truncated;
        let next_page_token = if has_more {
            let (dir, key) = if forward {
                (
                    "f",
                    selected.last().map(|r| r.key.clone()).unwrap_or_default(),
                )
            } else {
                (
                    "b",
                    selected.first().map(|r| r.key.clone()).unwrap_or_default(),
                )
            };
            format!("{scope_hash}.{cut}.{dir}.{key}")
        } else {
            String::new()
        };
        Ok(Paged {
            rows: selected.into_iter().map(|row| row.item).collect(),
            page: v1::PageInfo {
                next_page_token,
                has_more,
                total_count_hint: Some(total),
            },
            at: self.cursor(cut),
        })
    }
}
