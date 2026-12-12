//! Keep desired focus state separate from updates accepted by Wingy.
use std::sync::Mutex;

use wingy::dpi::{LogicalPosition, LogicalSize};
use wingy::window::{
    ImeCapabilities, ImeEnableRequest, ImeHint, ImePurpose, ImeRequest, ImeRequestData,
    ImeRequestError,
};

#[derive(Default)]
struct State {
    password: bool,
    enabled: bool,
    accepted: ImeRequestData,
    revision: u64,
}

#[derive(Default)]
pub(crate) struct Ime(Mutex<State>);

pub(crate) fn purpose(password: bool) -> ImeRequestData {
    ImeRequestData::default().with_hint_and_purpose(
        ImeHint::NONE,
        if password {
            ImePurpose::Password
        } else {
            ImePurpose::Normal
        },
    )
}

impl Ime {
    pub(crate) fn set_enabled(
        &self,
        enabled: bool,
        current: impl FnOnce() -> Option<ImeCapabilities>,
        mut send: impl FnMut(ImeRequest) -> Result<(), ImeRequestError>,
    ) {
        let (revision, password) = {
            let mut state = self.0.lock().unwrap();
            state.enabled = false;
            state.accepted = ImeRequestData::default();
            state.revision += 1;
            (state.revision, state.password)
        };
        if !enabled {
            let _ = send(ImeRequest::Disable);
            return;
        }
        let data = purpose(password).with_cursor_area(
            LogicalPosition::new(0., 0.).into(),
            LogicalSize::new(0., 0.).into(),
        );
        let caps = ImeCapabilities::new()
            .with_hint_and_purpose()
            .with_cursor_area();
        #[cfg(any(
            target_os = "ios",
            all(target_os = "android", feature = "android-game-activity")
        ))]
        let (caps, data) = (
            caps.with_surrounding_text(),
            data.with_surrounding_text(
                wingy::window::ImeSurroundingText::new(String::new(), 0, 0).unwrap(),
            ),
        );
        let request = ImeEnableRequest::new(caps, data).unwrap();
        // Focus can arrive both before and after layout. Reuse an active
        // session only when its capabilities match this editor's requirements.
        let reused = match send(ImeRequest::Enable(request)) {
            Ok(()) => false,
            Err(ImeRequestError::AlreadyEnabled) if current() == Some(caps) => true,
            Err(_) => return,
        };
        let desired = {
            let mut state = self.0.lock().unwrap();
            if state.revision != revision {
                return;
            }
            state.enabled = true;
            if !reused {
                state.accepted = purpose(password);
            }
            state.password
        };
        // The purpose may have changed while Enable was in progress.
        if reused || desired != password {
            self.update(purpose(desired), send);
        }
    }

    pub(crate) fn invalidate_context(&self) {
        let mut state = self.0.lock().unwrap();
        if state.enabled {
            state.accepted.surrounding_text = None;
            state.revision += 1;
        }
    }

    /// Each shell setter changes one field. A rejected update must be retried
    /// even if the next value equals the rejected request.
    pub(crate) fn update(
        &self,
        data: ImeRequestData,
        send: impl FnOnce(ImeRequest) -> Result<(), ImeRequestError>,
    ) {
        let revision = {
            let mut state = self.0.lock().unwrap();
            if let Some((_, purpose)) = data.hint_and_purpose {
                state.password = purpose == ImePurpose::Password;
            }
            if !state.enabled
                || (data.hint_and_purpose.is_none()
                    || data.hint_and_purpose == state.accepted.hint_and_purpose)
                    && (data.cursor_area.is_none()
                        || data.cursor_area == state.accepted.cursor_area)
                    && (data.surrounding_text.is_none()
                        || data.surrounding_text == state.accepted.surrounding_text)
            {
                return;
            }
            // Forget the old value before handing off to a potentially
            // reentrant window. A nested call may need to restore it.
            if data.hint_and_purpose.is_some() {
                state.accepted.hint_and_purpose = None;
            }
            if data.cursor_area.is_some() {
                state.accepted.cursor_area = None;
            }
            if data.surrounding_text.is_some() {
                state.accepted.surrounding_text = None;
            }
            state.revision += 1;
            state.revision
        };
        if send(ImeRequest::Update(data.clone())).is_err() {
            return;
        }
        let mut state = self.0.lock().unwrap();
        if state.revision != revision {
            return;
        }
        if data.hint_and_purpose.is_some() {
            state.accepted.hint_and_purpose = data.hint_and_purpose;
        }
        if data.cursor_area.is_some() {
            state.accepted.cursor_area = data.cursor_area;
        }
        if data.surrounding_text.is_some() {
            state.accepted.surrounding_text = data.surrounding_text;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(x: f64) -> ImeRequestData {
        ImeRequestData::default().with_cursor_area(
            LogicalPosition::new(x, 0.).into(),
            LogicalSize::new(10., 5.).into(),
        )
    }

    #[test]
    fn only_accepted_updates_are_deduplicated() {
        let ime = Ime::default();
        ime.set_enabled(true, || None, |_| Ok(()));
        for data in [
            purpose(true),
            area(123.),
            ImeRequestData::default().with_surrounding_text(
                wingy::window::ImeSurroundingText::new("x".into(), 1, 1).unwrap(),
            ),
        ] {
            let mut attempts = 0;
            for _ in 0..3 {
                ime.update(data.clone(), |_| {
                    attempts += 1;
                    if attempts == 1 {
                        Err(ImeRequestError::NotSupported)
                    } else {
                        Ok(())
                    }
                });
            }
            assert_eq!(attempts, 2);
        }
    }

    #[test]
    fn a_second_enable_can_reuse_an_active_window() {
        use std::cell::Cell;
        let ime = Ime::default();
        let caps = Cell::new(None);
        let mut requests = 0;
        ime.set_enabled(
            true,
            || caps.get(),
            |request| {
                requests += 1;
                if let ImeRequest::Enable(request) = request {
                    caps.set(Some(*request.capabilities()));
                    Err(ImeRequestError::AlreadyEnabled)
                } else {
                    assert_eq!(request, ImeRequest::Update(purpose(false)));
                    Ok(())
                }
            },
        );
        ime.update(area(123.), |_| {
            requests += 1;
            Ok(())
        });
        assert_eq!(requests, 3);
    }

    #[test]
    fn purpose_changed_during_enable_is_sent_afterwards() {
        let ime = Ime::default();
        let mut sent = false;
        ime.set_enabled(
            true,
            || None,
            |request| {
                if matches!(request, ImeRequest::Enable(_)) {
                    ime.update(purpose(true), |_| panic!("enable still pending"));
                } else {
                    assert_eq!(request, ImeRequest::Update(purpose(true)));
                    sent = true;
                }
                Ok(())
            },
        );
        assert!(sent);
    }

    #[test]
    fn context_invalidated_while_sending_is_retried() {
        let ime = Ime::default();
        ime.set_enabled(true, || None, |_| Ok(()));
        let data = ImeRequestData::default().with_surrounding_text(
            wingy::window::ImeSurroundingText::new("x".into(), 1, 1).unwrap(),
        );
        ime.update(data.clone(), |_| {
            ime.invalidate_context();
            Ok(())
        });
        let mut sent = false;
        ime.update(data, |_| {
            sent = true;
            Ok(())
        });
        assert!(sent);
    }

    #[test]
    fn focus_change_during_update_invalidates_the_old_result() {
        let ime = Ime::default();
        ime.set_enabled(true, || None, |_| Ok(()));
        ime.update(area(10.), |_| {
            ime.set_enabled(false, || None, |_| Ok(()));
            ime.set_enabled(true, || None, |_| Ok(()));
            Ok(())
        });
        let mut sent = false;
        ime.update(area(10.), |_| {
            sent = true;
            Ok(())
        });
        assert!(sent);
    }
}
