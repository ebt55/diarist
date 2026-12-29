//! Text typed into a line and not saved yet lives in the page only. So the
//! page says when there is some (`set_unsaved_text`), and Diarist asks it
//! before it closes: the window's X, Quit in the tray and a restart send
//! `app:closing`, and the page asks the user. A page that does not even say
//! that it asks (it hangs, or crashed) does not keep the app open. Update and
//! move are refused before they begin, like during a recording (`REFUSED`).
//! Quit during a move of the data folder is asked about there, too.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use serde::Deserialize;
use tauri::{AppHandle, Emitter, Manager, State};

/// How long the page has to say that it asks the user. The user then has all
/// the time there is.
const HEARD_WITHIN: Duration = Duration::from_secs(3);

/// Why an update or a move of the data folder does not start now.
/// The page marks the meeting in its list; its title does not go into the log.
pub(crate) const REFUSED: &str =
    "A text you typed into a line is not saved yet; the list marks the meeting with \"unsaved text\". Press Enter in that line to save it, or Esc to leave it, then try again.";

/// The page's answer to `app:closing`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClosingAnswer {
    /// The user is being asked.
    Asking,
    Close,
    Stay,
}

#[derive(Default)]
pub(crate) struct Closing(Mutex<Inner>);

#[derive(Default)]
struct Inner {
    unsaved: bool,
    /// Where the answers to the newest question go.
    asked: Option<Sender<ClosingAnswer>>,
}

impl Closing {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A new question. One that is not answered yet ends here, unanswered.
    fn ask(&self) -> Receiver<ClosingAnswer> {
        let (tx, rx) = mpsc::channel();
        self.lock().asked = Some(tx);
        rx
    }

    fn answer(&self, answer: ClosingAnswer) {
        if let Some(asked) = &self.lock().asked {
            // Nobody waits any more: the app is closing already.
            let _ = asked.send(answer);
        }
    }
}

/// Whether the app may close, from the answers that come in.
fn decide(answers: &Receiver<ClosingAnswer>, heard_within: Duration) -> bool {
    match answers.recv_timeout(heard_within) {
        Ok(ClosingAnswer::Asking) => matches!(answers.recv(), Ok(ClosingAnswer::Close)),
        Ok(answer) => answer == ClosingAnswer::Close,
        Err(RecvTimeoutError::Timeout) => {
            log::warn!("the page does not answer; closing without its word");
            true
        }
        // Asked again meanwhile: that question decides.
        Err(RecvTimeoutError::Disconnected) => false,
    }
}

pub(crate) fn has_unsaved_text(app: &AppHandle) -> bool {
    app.state::<Closing>().lock().unsaved
}

/// Ends the app; first asks the user if text would be lost, or a move of the
/// data folder ended halfway.
pub(crate) fn quit(app: &AppHandle) {
    let asks = has_unsaved_text(app) || crate::commands::is_moving(app);
    close(app, asks, |app| app.exit(0));
}

/// Restarts it; first asks the user if text would be lost.
pub(crate) fn restart(app: &AppHandle) {
    close(app, has_unsaved_text(app), |app| {
        log::info!("restarting");
        // The new process must not find this one's single-instance lock.
        tauri_plugin_single_instance::destroy(app);
        app.request_restart();
    });
}

fn close(app: &AppHandle, asks: bool, end: fn(&AppHandle)) {
    if !asks {
        end(app);
        return;
    }
    // From the tray the window may be hidden.
    crate::tray::show_main(app);
    let app = app.clone();
    let answers = app.state::<Closing>().ask();
    std::thread::spawn(move || {
        if app.emit("app:closing", ()).is_err() || decide(&answers, HEARD_WITHIN) {
            end(&app);
        }
    });
}

#[tauri::command(rename_all = "snake_case")]
pub fn set_unsaved_text(closing: State<'_, Closing>, unsaved: bool) {
    closing.lock().unsaved = unsaved;
}

#[tauri::command(rename_all = "snake_case")]
pub fn answer_closing(closing: State<'_, Closing>, answer: ClosingAnswer) {
    closing.answer(answer);
}

#[cfg(test)]
mod tests {
    use super::ClosingAnswer::{Asking, Close, Stay};
    use super::*;

    const SOON: Duration = Duration::from_millis(20);

    #[test]
    fn the_user_decides_and_may_take_time() {
        for (last, closes) in [(Close, true), (Stay, false)] {
            let closing = std::sync::Arc::new(Closing::default());
            let answers = closing.ask();
            closing.answer(Asking);
            let later = std::sync::Arc::clone(&closing);
            let user = std::thread::spawn(move || {
                std::thread::sleep(SOON * 4);
                later.answer(last);
            });
            assert_eq!(decide(&answers, SOON), closes);
            user.join().unwrap();
        }
    }

    #[test]
    fn a_page_that_is_not_heard_does_not_keep_the_app_open() {
        let closing = Closing::default();
        assert!(decide(&closing.ask(), SOON));
    }

    #[test]
    fn asked_again_the_newer_question_decides() {
        let closing = Closing::default();
        let first = closing.ask();
        closing.answer(Asking);
        let second = closing.ask();
        closing.answer(Close);
        assert!(!decide(&first, SOON));
        assert!(decide(&second, SOON));
    }

    #[test]
    fn an_answer_without_a_question_does_nothing() {
        Closing::default().answer(Close);
    }
}
