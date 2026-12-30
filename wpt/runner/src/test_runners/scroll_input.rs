//! WPT single-source scroll actions use the same hit testing and event
//! dispatch as the shell, including default actions and scroll chaining.
use apace_dom::Document;
use apace_traits::events::{
    ApacePointerEvent, ApacePointerId, ApaceWheelDelta, ApaceWheelEvent, ApaceWheelPhase,
    ApaceWheelSource, MouseEventButton, MouseEventButtons, PointerCoords, UiEvent,
};
use apace_vibey_script::ScriptDocument;

pub(super) fn dispatch(doc: &mut ScriptDocument, input: &serde_json::Value) {
    let [Some(x), Some(y), Some(dx), Some(dy)] = ["x", "y", "dx", "dy"].map(|k| input[k].as_f64())
    else {
        return;
    };
    doc.inner_mut().resolve(0.);
    log::debug!("Native scroll input {input}");
    let coords = |doc: &ScriptDocument, x: f64, y: f64| {
        let offset = doc.inner().viewport_scroll();
        PointerCoords {
            page_x: (x + offset.x) as f32,
            page_y: (y + offset.y) as f32,
            client_x: x as f32,
            client_y: y as f32,
            screen_x: x as f32,
            screen_y: y as f32,
        }
    };
    match input["kind"].as_str() {
        Some("wheel") => {
            let coords = coords(doc, x, y);
            doc.inner_mut().set_hover_to(coords.page_x, coords.page_y);
            // Exercise the platform's gesture phases as well as discrete
            // wheels without changing tests or the exposed CSS values.
            let trackpad = std::env::var_os("APACE_WPT_TRACKPAD").is_some();
            let wheel = |phase, dx, dy| {
                UiEvent::Wheel(ApaceWheelEvent {
                    coords,
                    delta: ApaceWheelDelta::Pixels(dx, dy),
                    source: if trackpad {
                        ApaceWheelSource::Finger
                    } else {
                        ApaceWheelSource::Wheel
                    },
                    phase,
                    mods: Default::default(),
                    buttons: Default::default(),
                    element: Default::default(),
                })
            };
            if trackpad {
                doc.handle_ui_event(wheel(ApaceWheelPhase::Started, -dx, -dy));
                doc.handle_ui_event(wheel(ApaceWheelPhase::Ended, 0., 0.));
            } else {
                doc.handle_ui_event(wheel(ApaceWheelPhase::Moved, -dx, -dy));
            }
        }
        Some("touch") => {
            let finger = |doc: &ScriptDocument, fraction: f64, pressed: bool| ApacePointerEvent {
                coords: coords(doc, x - dx * fraction, y - dy * fraction),
                id: ApacePointerId::Finger(1),
                is_primary: true,
                mods: Default::default(),
                button: MouseEventButton::Main,
                buttons: if pressed {
                    MouseEventButtons::Primary
                } else {
                    MouseEventButtons::None
                },
                details: Default::default(),
                element: Default::default(),
                active_pointers: Default::default(),
            };
            doc.handle_ui_event(UiEvent::PointerDown(finger(doc, 0., true)));
            // Deliver intermediate samples so pan recognition and touch-action
            // run before the pointer leaves the original scroll container.
            let steps = (dx.hypot(dy) / 10.).ceil().clamp(1., 120.) as u32;
            for i in 1..=steps {
                doc.handle_ui_event(UiEvent::PointerMove(finger(
                    doc,
                    f64::from(i) / f64::from(steps),
                    true,
                )));
            }
            doc.handle_ui_event(UiEvent::PointerUp(finger(doc, 1., false)));
        }
        _ => {}
    }
}
