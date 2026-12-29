//! Gives a running OpenH264 encoder another bitrate. The crate can only do that by starting again, which costs a keyframe.
//! The only unsafe code of the CPU encoder; its tests are in `software.rs`.
#![allow(unsafe_code)]
use openh264::encoder::Encoder;
use openh264_sys2::{
    ENCODER_OPTION, ENCODER_OPTION_BITRATE, ENCODER_OPTION_MAX_BITRATE, SBitrateInfo, SPATIAL_LAYER_0,
};

/// `before` is the bitrate it has now. False when the encoder refuses, as it does before its first picture; then a new one is needed.
pub fn set(encoder: &mut Encoder, before: u32, bitrate: u32) -> bool {
    // OpenH264 refuses a target above the limit, and the crate sets both to the same. So the limit goes up before the target and
    // down after it.
    option(encoder, ENCODER_OPTION_MAX_BITRATE, before.max(bitrate))
        && option(encoder, ENCODER_OPTION_BITRATE, bitrate)
        && option(encoder, ENCODER_OPTION_MAX_BITRATE, bitrate)
}

/// Only for the two options above.
fn option(encoder: &mut Encoder, which: ENCODER_OPTION, bitrate: u32) -> bool {
    // There is one layer. For "all layers" the limit would be stored where nothing reads it.
    let mut wanted = SBitrateInfo { iLayer: SPATIAL_LAYER_0, iBitrate: bitrate.min(i32::MAX as u32) as i32 };
    // SAFETY: `raw_api` is unsafe because the encoder could be ended or set up again behind the crate's back; neither happens here.
    // `set_option` wants a pointer to what the option takes, which for both is one SBitrateInfo. It is copied before the call returns.
    // An encoder that is not set up yet, as before its first picture, answers with an error and touches nothing.
    unsafe { encoder.raw_api().set_option(which, (&raw mut wanted).cast()) == 0 }
}
