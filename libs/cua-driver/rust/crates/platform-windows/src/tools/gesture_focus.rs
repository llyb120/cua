// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Unlike a launch, a pointer gesture has an exact target HWND. A sibling
//! window or a popup in the same process may legitimately take focus (#8813).

use std::collections::HashSet;

pub(super) struct GestureFocus {
    prior: u64,
    target: u64,
    pid: u32,
    prior_overlays: HashSet<u64>,
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Wait,
    Restore,
    Stop,
}

impl GestureFocus {
    fn needs_guard(&self) -> bool {
        self.prior != 0 && self.target != 0 && self.prior != self.target && self.pid != 0
    }

    fn has_new_overlay(&self, current_overlays: &[u64]) -> bool {
        current_overlays
            .iter()
            .any(|hwnd| *hwnd != 0 && *hwnd != self.target && !self.prior_overlays.contains(hwnd))
    }

    fn action(&self, foreground: u64, owner: Option<u32>, current_overlays: &[u64]) -> Action {
        if !self.needs_guard() {
            return Action::Stop;
        }
        if foreground == 0 || foreground == self.prior {
            // A renderer may activate the target asynchronously.
            Action::Wait
        } else if foreground == self.target && owner == Some(self.pid) {
            // Non-activating owned popups (emoji pickers, dropdowns, custom
            // menus) leave `GetForegroundWindow()` on `self.target` and
            // auto-dismiss on `WM_ACTIVATEAPP(FALSE)` if we bounce focus back
            // to `prior`. Preserve foreground when a new overlay appeared.
            if self.has_new_overlay(current_overlays) {
                Action::Stop
            } else {
                Action::Restore
            }
        } else {
            // Retire the guard on any other activation, even if the target
            // comes back later during the polling interval.
            Action::Stop
        }
    }

    #[cfg(target_os = "windows")]
    pub(super) fn capture(target: u64, pid: u32) -> Self {
        use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
        let prior = unsafe { GetForegroundWindow() }.0 as u64;
        let prior_overlays = if prior != 0 && target != 0 && prior != target && pid != 0 {
            crate::win32::interactive_same_process_overlays(target)
                .into_iter()
                .collect()
        } else {
            HashSet::new()
        };
        Self {
            prior,
            target,
            pid,
            prior_overlays,
        }
    }

    #[cfg(target_os = "windows")]
    pub(super) fn restore_after_gesture(self) {
        use std::time::{Duration, Instant};
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetForegroundWindow, IsWindow, SetForegroundWindow,
        };

        if !self.needs_guard() {
            return;
        }
        tokio::spawn(async move {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                let foreground = unsafe { GetForegroundWindow() }.0 as u64;
                let owner = crate::win32::window_owner_pid(foreground);
                let current_overlays = if foreground == self.target && owner == Some(self.pid) {
                    crate::win32::interactive_same_process_overlays(self.target)
                } else {
                    Vec::new()
                };
                match self.action(foreground, owner, &current_overlays) {
                    Action::Stop => return,
                    Action::Restore => {
                        let prior = HWND(self.prior as *mut _);
                        unsafe {
                            if IsWindow(Some(prior)).as_bool()
                                && GetForegroundWindow().0 as u64 == self.target
                                && !self.has_new_overlay(
                                    &crate::win32::interactive_same_process_overlays(self.target),
                                )
                            {
                                let _ = SetForegroundWindow(prior);
                            }
                        }
                        return;
                    }
                    Action::Wait => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gesture_restores_only_its_own_activation() {
        let click = GestureFocus {
            prior: 1,
            target: 1,
            pid: 42,
            prior_overlays: HashSet::new(),
        };
        // Clicking foreground A must leave a subsequent switch to B alone.
        assert_eq!(click.action(2, Some(42), &[]), Action::Stop);
        assert_eq!(click.action(1, Some(42), &[]), Action::Stop);

        let drag = GestureFocus {
            prior: 3,
            prior_overlays: HashSet::new(),
            ..click
        };
        assert_eq!(drag.action(3, Some(7), &[]), Action::Wait);
        assert_eq!(drag.action(0, None, &[]), Action::Wait);
        assert_eq!(drag.action(1, Some(42), &[]), Action::Restore);
        assert_eq!(drag.action(2, Some(42), &[]), Action::Stop);
        assert_eq!(drag.action(1, Some(7), &[]), Action::Stop);
    }

    #[test]
    fn gesture_skips_restore_when_new_same_process_overlay_opens() {
        let focus = GestureFocus {
            prior: 100,
            target: 200,
            pid: 42,
            prior_overlays: HashSet::from([67564]),
        };
        // A pre-existing persistent helper overlay must not block normal focus restore.
        assert_eq!(focus.action(200, Some(42), &[67564]), Action::Restore);
        // A newly opened non-activating owned popup (e.g. emoji picker) must keep focus.
        assert_eq!(focus.action(200, Some(42), &[67564, 38406744]), Action::Stop);
        // Target itself or zero handles never count as a new overlay.
        assert_eq!(focus.action(200, Some(42), &[0, 200, 67564]), Action::Restore);
    }
}
