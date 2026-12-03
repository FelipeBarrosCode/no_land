use crate::{
    models::app_state::MoonlightPreferences,
    moonlight::domain::{Codec, DecoderPreference, MoonlightError, StreamPreferences},
};

/// Platform support for explicit decoder policies, not a GPU/codec availability probe.
pub const fn decoder_selection_supported() -> bool {
    cfg!(target_os = "linux")
}

/// Shared Settings supply the base only; callers still merge host then session patches.
/// Legacy pacing controls remain separate from embedded latency preferences.
pub fn apply_shared_video_audio_defaults(
    defaults: &mut StreamPreferences,
    shared: &MoonlightPreferences,
) -> Result<(), MoonlightError> {
    // Only Automatic may fall back. Forced codecs must fail negotiation when unsupported.
    let codecs = match shared.videocfg {
        0 => vec![Codec::Hevc, Codec::H264],
        1 => vec![Codec::H264],
        2 => vec![Codec::Hevc],
        3 => vec![Codec::Av1],
        _ => {
            return Err(MoonlightError::Validation(
                "video codec must be Automatic, H.264, HEVC, or AV1".into(),
            ))
        }
    };
    // Non-Linux renderers retain their existing selection behavior. In particular,
    // saving unrelated Settings must not activate a legacy shared decoder value.
    if decoder_selection_supported() {
        defaults.video.decoder_preference = match shared.videodec {
            0 => DecoderPreference::Automatic,
            1 => DecoderPreference::Software,
            2 => DecoderPreference::Hardware,
            _ => {
                return Err(MoonlightError::Validation(
                    "video decoder must be Automatic, Software, or Hardware".into(),
                ))
            }
        };
    }
    defaults.video.width = shared.width;
    defaults.video.height = shared.height;
    defaults.video.fps = shared.fps;
    defaults.video.bitrate_kbps = shared.bitrate;
    defaults.video.codec_preference = codecs;
    defaults.video.hdr = shared.hdr != 0;
    defaults.video.yuv444 = shared.yuv444 != 0;
    defaults.audio.play_on_host = shared.hostaudio != 0;
    Ok(())
}

pub fn validate_shared_defaults_update(
    requested: &StreamPreferences,
    shared: &MoonlightPreferences,
) -> Result<(), MoonlightError> {
    let mut effective = requested.clone();
    apply_shared_video_audio_defaults(&mut effective, shared)?;
    if effective != *requested {
        return Err(MoonlightError::Validation(
            "Shared video/audio defaults are managed by Settings. Save those changes with \
             update_moonlight_preferences; moonlight_update_preferences may only change \
             embedded-only fields while retaining the current shared defaults."
                .into(),
        ));
    }
    Ok(())
}
