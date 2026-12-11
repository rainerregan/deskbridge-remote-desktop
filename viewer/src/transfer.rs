//! What the window title says about file transfers.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use deskbridge_files::{Direction, Event, files_text, names_text, size_text};

/// How long the result of a transfer stays in the title.
pub const SHOW_RESULT_FOR: Duration = Duration::from_secs(15);

/// One line about file transfers, shown at the start of the window title.
#[derive(Default)]
pub struct Status {
    line: Mutex<Option<(String, Option<Instant>)>>,
}

impl Status {
    /// Show `text`, for `lasts` or until replaced.
    pub fn set(&self, text: String, lasts: Option<Duration>) {
        *self.line.lock().unwrap_or_else(PoisonError::into_inner) = Some((text, lasts.map(|d| Instant::now() + d)));
    }

    pub fn current(&self) -> Option<String> {
        let mut line = self.line.lock().unwrap_or_else(PoisonError::into_inner);
        if line.as_ref().is_some_and(|(_, until)| until.is_some_and(|until| Instant::now() >= until)) {
            *line = None;
        }
        line.as_ref().map(|(text, _)| text.clone())
    }
}

/// What to say about `event`, and for how long (`None`: until the next one).
pub fn describe(event: &Event, host: &str) -> (String, Option<Duration>) {
    let percent = |done: u64, total: u64| (done * 100).checked_div(total).unwrap_or(100);
    match event {
        Event::Started { direction: Direction::Sending, files, bytes, .. } => {
            (format!("Sending {} ({}) to {host}", files_text(*files), size_text(*bytes)), None)
        }
        Event::Started { direction: Direction::Receiving, files, bytes, .. } => {
            (format!("Receiving {} ({}) from {host}", files_text(*files), size_text(*bytes)), None)
        }
        Event::Progress { direction: Direction::Sending, done, total, .. } => {
            (format!("Sending to {host}: {}% of {}", percent(*done, *total), size_text(*total)), None)
        }
        Event::Progress { direction: Direction::Receiving, done, total, .. } => {
            (format!("Receiving from {host}: {}% of {}", percent(*done, *total), size_text(*total)), None)
        }
        Event::Saved { direction: Direction::Sending, folder, names, .. } => {
            (format!("Sent {} to {folder} on {host}", names_text(names)), Some(SHOW_RESULT_FOR))
        }
        Event::Saved { direction: Direction::Receiving, folder, names, .. } => {
            (format!("Saved {} in {folder}", names_text(names)), Some(SHOW_RESULT_FOR))
        }
        Event::Failed { direction: Direction::Sending, reason, .. } => {
            (format!("Sending stopped: {reason}"), Some(SHOW_RESULT_FOR))
        }
        Event::Failed { direction: Direction::Receiving, reason, .. } => {
            (format!("Receiving stopped: {reason}"), Some(SHOW_RESULT_FOR))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_reads_naturally_and_results_expire() {
        let progress = Event::Progress { id: 1, direction: Direction::Receiving, done: 450, total: 1000 };
        assert_eq!(describe(&progress, "MacBook").0, "Receiving from MacBook: 45% of 1.0 KB");
        let saved = Event::Saved {
            id: 1,
            direction: Direction::Sending,
            folder: "/Users/me/Downloads".into(),
            names: vec!["a.txt".into(), "b".into(), "c".into()],
        };
        assert_eq!(describe(&saved, "MacBook"), ("Sent a.txt and 2 more to /Users/me/Downloads on MacBook".into(), Some(SHOW_RESULT_FOR)));

        let status = Status::default();
        status.set("working".into(), None);
        assert_eq!(status.current().as_deref(), Some("working"));
        status.set("done".into(), Some(Duration::ZERO));
        assert_eq!(status.current(), None);
    }
}
