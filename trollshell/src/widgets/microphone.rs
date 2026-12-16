use hytte::futures_signals::map_ref;
use hytte::gtk::{self, prelude::*};
use hytte::prelude::*;
use hytte::services::pipewire::{self, Source};

use crate::components::layout::toggle_class;

pub fn widget(monitor: &Monitor) -> gtk::Widget {
    let btn =
        crate::components::chip::indicator("ts-microphone", crate::modal::Page::Audio, monitor);

    let icon = gtk::Image::new();
    btn.set_child(Some(&icon));

    // Show the mic as "off" unless an app is actually recording. When
    // something records, reflect the default source's mute / volume state.
    let combined = map_ref! {
        let sources = pipewire::sources(),
        let records = pipewire::record_streams() => {
            let default = sources.iter().find(|s| s.is_default).cloned();
            let recording = !records.is_empty();
            (default, recording)
        }
    };

    let btn_for_bind = btn.clone();
    bind(
        combined,
        &icon,
        move |w, (default, recording): (Option<Source>, bool)| {
            let (name, recording) = icon_state(default.as_ref(), recording);
            w.set_icon_name(Some(name));
            toggle_class(&btn_for_bind, "ts-microphone-recording", recording);
        },
    );

    btn.upcast()
}

/// Returns (icon name, whether an app is actively recording).
fn icon_state(source: Option<&Source>, recording: bool) -> (&'static str, bool) {
    match source {
        None => ("audio-input-microphone-symbolic", false),
        Some(s) if s.muted => ("microphone-sensitivity-muted-symbolic", false),
        _ if !recording => ("audio-input-microphone-symbolic", false),
        // Not reported yet: `volume` is the backend's 0.0 placeholder, not a
        // level, so the "low" icon would be a lie. Show the neutral one.
        Some(s) if !s.volume_known => ("audio-input-microphone-symbolic", true),
        Some(s) if s.volume < 0.34 => ("microphone-sensitivity-low-symbolic", true),
        Some(s) if s.volume < 0.67 => ("microphone-sensitivity-medium-symbolic", true),
        Some(_) => ("microphone-sensitivity-high-symbolic", true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(volume: f64, volume_known: bool) -> Source {
        Source {
            id: 1,
            name: "mic".to_owned(),
            description: String::new(),
            volume,
            muted: false,
            is_default: true,
            volume_known,
        }
    }

    /// A default source that has not reported its volume reads the 0.0
    /// placeholder; while recording it shows the neutral icon, not "low".
    #[test]
    fn an_unreported_mic_shows_the_neutral_recording_icon() {
        assert_eq!(
            icon_state(Some(&source(0.0, false)), true),
            ("audio-input-microphone-symbolic", true)
        );
        assert_eq!(
            icon_state(Some(&source(0.0, true)), true),
            ("microphone-sensitivity-low-symbolic", true),
            "a real 0 % is a level"
        );
    }
}
