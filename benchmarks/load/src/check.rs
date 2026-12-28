//! What a correct reply to each operation holds. An operation counts only if its reply passes.

use serde_json::Value;

/// Artifact chunks in one `stream` operation.
pub const CHUNKS: usize = 16;

const COMPLETED: &str = "TASK_STATE_COMPLETED";
const CANCELED: &str = "TASK_STATE_CANCELED";

fn expect(what: &str, found: &Value, wanted: &str) -> Result<(), String> {
    match found.as_str() {
        Some(text) if text == wanted => Ok(()),
        _ => Err(format!("{what}: wanted {wanted}, found {found}")),
    }
}

/// The task an `echo <nonce>` message gives.
pub fn completed(task: &Value, nonce: &str) -> Result<(), String> {
    expect("state", &task["status"]["state"], COMPLETED)?;
    expect("artifact", &task["artifacts"][0]["parts"][0]["text"], nonce)
}

/// The reply to cancelling `id`.
pub fn canceled(task: &Value, id: &str) -> Result<(), String> {
    expect("id", &task["id"], id)?;
    expect("state", &task["status"]["state"], CANCELED)
}

/// Reads one `stream <nonce>` reply event by event.
pub struct Stream<'a> {
    nonce: &'a str,
    events: usize,
    chunks: usize,
    ended: bool,
}

impl<'a> Stream<'a> {
    pub fn new(nonce: &'a str) -> Self {
        Self {
            nonce,
            events: 0,
            chunks: 0,
            ended: false,
        }
    }

    pub fn event(&mut self, event: &Value) -> Result<(), String> {
        if self.ended {
            return Err(format!("event after the terminal status: {event}"));
        }
        self.events += 1;
        if self.events == 1 {
            return match event["task"]["id"].as_str() {
                Some(_) => Ok(()),
                None => Err(format!("first event is not the task: {event}")),
            };
        }
        if let Some(update) = event.get("artifactUpdate") {
            let wanted = format!("{}-{}", self.nonce, self.chunks);
            self.chunks += 1;
            return expect("chunk", &update["artifact"]["parts"][0]["text"], &wanted);
        }
        match event["statusUpdate"]["status"]["state"].as_str() {
            Some("TASK_STATE_WORKING") => Ok(()),
            Some(COMPLETED) => {
                self.ended = true;
                Ok(())
            }
            _ => Err(format!("unexpected event: {event}")),
        }
    }

    pub fn finish(self) -> Result<(), String> {
        if self.chunks != CHUNKS {
            return Err(format!("{} chunks of {CHUNKS}", self.chunks));
        }
        if !self.ended {
            return Err("no terminal status".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn task(state: &str, text: &str) -> Value {
        json!({"id": "t", "status": {"state": state}, "artifacts": [{"parts": [{"text": text}]}]})
    }

    fn stream(chunks: usize, terminal: bool) -> Result<(), String> {
        let mut check = Stream::new("n");
        check.event(&json!({"task": {"id": "t"}}))?;
        check.event(&json!({"statusUpdate": {"status": {"state": "TASK_STATE_WORKING"}}}))?;
        for i in 0..chunks {
            check.event(
                &json!({"artifactUpdate": {"artifact": {"parts": [{"text": format!("n-{i}")}]}}}),
            )?;
        }
        if terminal {
            check.event(&json!({"statusUpdate": {"status": {"state": COMPLETED}}}))?;
        }
        check.finish()
    }

    #[test]
    fn a_completed_task_passes() {
        assert_eq!(completed(&task(COMPLETED, "n"), "n"), Ok(()));
    }

    #[test]
    fn a_failed_task_is_an_error() {
        assert!(completed(&task("TASK_STATE_FAILED", "n"), "n").is_err());
    }

    #[test]
    fn a_reply_to_another_request_is_an_error() {
        assert!(completed(&task(COMPLETED, "other"), "n").is_err());
    }

    #[test]
    fn a_reply_for_another_task_is_an_error() {
        assert_eq!(canceled(&task(CANCELED, ""), "t"), Ok(()));
        assert!(canceled(&task(CANCELED, ""), "u").is_err());
    }

    #[test]
    fn a_whole_stream_passes() {
        assert_eq!(stream(CHUNKS, true), Ok(()));
    }

    #[test]
    fn a_stream_with_a_missing_chunk_is_an_error() {
        assert!(stream(CHUNKS - 1, true).is_err());
    }

    #[test]
    fn a_stream_without_a_terminal_status_is_an_error() {
        assert!(stream(CHUNKS, false).is_err());
    }

    #[test]
    fn a_stream_with_a_repeated_chunk_is_an_error() {
        let mut check = Stream::new("n");
        check.event(&json!({"task": {"id": "t"}})).unwrap();
        let chunk = json!({"artifactUpdate": {"artifact": {"parts": [{"text": "n-0"}]}}});
        assert_eq!(check.event(&chunk), Ok(()));
        assert!(check.event(&chunk).is_err());
    }
}
