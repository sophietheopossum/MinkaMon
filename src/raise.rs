//! MinkaMon's main window brought to the front when MinkaMon is started
//! again while it floats (`AppState::on_duplicate`; on the ScreenPad the
//! layer is lifted instead, and nothing here is used).
//!
//! A Wayland client cannot activate its own window, so MinkaMon asks the
//! compositor, which `minka_ipc::raise` does on a connection of its own:
//! `workspaces.get`, then `windows.activate` for the main window, unless
//! that window is in front already (focused, not minimised, on the
//! workspace that is shown, and not a tile), which an activate would
//! minimise. Until 4/12/2026 MinkaMon activated it whatever it was, and a
//! second launch minimised a main window that was in front.
//!
//! Which window is the main one is [`main_window`]'s rule.

use crate::ipc::{MAIN_ROLE, MAIN_TITLE};
use minka_ipc::raise::{self, Raise};
use minka_ipc::{IpcClient, RequestError};
use serde_json::Value;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

/// How long one raise may take, both requests together. The compositor
/// answers in a few milliseconds; this is for one that is stalled.
const RAISE_WAIT: Duration = Duration::from_secs(2);

/// What the log calls the window that was looked for.
const WINDOW: &str = "role minkamon.main or title MinkaMon";

/// What a raise comes to over `view`, a `workspaces.get` result. The main
/// window is the one with the role MinkaMon claims for it ([`MAIN_ROLE`],
/// `AppState::claim_roles`), wherever it is in the result. Only when no
/// window has that role, as before the first claim, it is the first whose
/// title is the main window's ([`MAIN_TITLE`]), which is the window the
/// claim would be made for. A satellite has neither: its title is
/// "MinkaMon // CPU" and its role "minkamon.cpu".
pub fn main_window(view: &Value) -> Raise {
    let by_role = |window: &Value| window["role"].as_str() == Some(MAIN_ROLE);
    let by_title = |window: &Value| window["title"].as_str() == Some(MAIN_TITLE);
    match raise::choose(view, by_role) {
        Raise::NoWindow => raise::choose(view, by_title),
        found => found,
    }
}

/// One raise on the session's socket: asks the compositor for its windows
/// and, unless the main window is in front already, to activate it.
fn raise_main() -> Result<Raise, RequestError> {
    let socket = IpcClient::socket_path().ok_or(RequestError::NoSocket)?;
    raise::raise_chosen_at(&socket, main_window, RAISE_WAIT)
}

/// Raises the main window on a thread of its own, for the compositor's
/// answers are waited for, which the thread that draws must not do. A
/// raise that did not bring the window up says why in the log.
pub fn start() {
    let spawned = std::thread::Builder::new()
        .name("minkamon-raise".into())
        .spawn(|| {
            // One raise at a time. Two at once could both find the window
            // behind and both activate it, and the second activate would
            // minimise the window the first had just brought up.
            static ONE: Mutex<()> = Mutex::new(());
            let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(why) = raise::trouble(&raise_main(), WINDOW) {
                minka_note::note!("minkamon: {why}");
            }
        });
    if let Err(e) = spawned {
        minka_note::note!("minkamon: started again, and the window could not be raised: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A window as `workspaces.get` gives it, but for its rect.
    fn window(id: &str, title: &str, role: Option<&str>, focused: bool, minimized: bool) -> Value {
        json!({
            "id": id,
            "appId": "minkamon",
            "title": title,
            "focused": focused,
            "maximized": false,
            "minimized": minimized,
            "fullscreen": false,
            "lastFocusedAt": 0,
            "role": role,
        })
    }

    /// The main window, with its role claimed or not.
    fn main(id: &str, claimed: bool, focused: bool, minimized: bool) -> Value {
        window(
            id,
            MAIN_TITLE,
            claimed.then_some(MAIN_ROLE),
            focused,
            minimized,
        )
    }

    /// The CPU satellite, which is focused when the main window is not.
    fn satellite(focused: bool) -> Value {
        window(
            "w2",
            "MinkaMon // CPU",
            Some("minkamon.cpu"),
            focused,
            false,
        )
    }

    /// A result of `workspaces.get` with one monitor and `windows` on its
    /// one workspace, which is shown or not.
    fn view(shown: bool, windows: Value) -> Value {
        json!({
            "currentMonitor": "eDP-1",
            "monitors": [{ "name": "eDP-1", "workspaces": [{
                "index": 1,
                "active": shown,
                "isTiled": false,
                "windows": windows,
            }] }],
        })
    }

    fn activate(id: &str) -> Raise {
        Raise::Activate(id.to_owned())
    }

    #[test]
    fn a_main_window_in_front_is_left_alone() {
        // Activating it would minimise it, which is what a second launch
        // did until 4/12/2026. With its role claimed, and before.
        for claimed in [true, false] {
            let front = view(
                true,
                json!([satellite(false), main("w1", claimed, true, false)]),
            );
            assert_eq!(main_window(&front), Raise::InFront, "claimed: {claimed}");
        }
    }

    #[test]
    fn a_main_window_that_is_not_in_front_is_activated() {
        for claimed in [true, false] {
            // Behind its satellite, which has the focus.
            let behind = view(
                true,
                json!([satellite(true), main("w1", claimed, false, false)]),
            );
            assert_eq!(main_window(&behind), activate("w1"), "claimed: {claimed}");
            // Minimised, focused or not.
            for focused in [true, false] {
                let minimised = view(true, json!([main("w1", claimed, focused, true)]));
                assert_eq!(
                    main_window(&minimised),
                    activate("w1"),
                    "claimed: {claimed}"
                );
            }
            // Focused still, on a workspace the monitor no longer shows.
            let hidden = view(false, json!([main("w1", claimed, true, false)]));
            assert_eq!(main_window(&hidden), activate("w1"), "claimed: {claimed}");
        }
    }

    #[test]
    fn the_window_with_the_main_role_is_the_one_wherever_it_is() {
        // Another window of the same title comes first and has the focus:
        // the role decides, and that window's focus says nothing of ours.
        let other = window("w9", MAIN_TITLE, None, true, false);
        let windows = json!([other, satellite(false), main("w1", true, false, false)]);
        assert_eq!(main_window(&view(true, windows)), activate("w1"));
        // The same with the main window in front and the other one not.
        let other = window("w9", MAIN_TITLE, None, false, false);
        let windows = json!([other, main("w1", true, true, false)]);
        assert_eq!(main_window(&view(true, windows)), Raise::InFront);
    }

    #[test]
    fn with_no_role_claimed_the_first_window_of_the_main_title_is_the_one() {
        let windows = json!([
            satellite(true),
            main("w1", false, false, false),
            main("w3", false, false, false),
        ]);
        assert_eq!(main_window(&view(true, windows)), activate("w1"));
    }

    #[test]
    fn a_satellite_is_never_the_one() {
        // Only satellites, one of them focused: there is no main window to
        // raise, and nothing is activated.
        let windows = json!([
            satellite(true),
            window("w3", "MinkaMon // GPU", Some("minkamon.gpu"), false, false),
            window("w4", "MinkaMon // GLOBE", None, false, true),
        ]);
        assert_eq!(main_window(&view(true, windows)), Raise::NoWindow);
        assert_eq!(main_window(&json!({ "monitors": [] })), Raise::NoWindow);
    }
}
