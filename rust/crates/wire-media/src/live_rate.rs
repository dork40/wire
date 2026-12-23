//! Gives a running OpenH264 encoder another bitrate. The crate can only do that by starting again, which costs a keyframe.
#![allow(unsafe_code)]
use openh264::encoder::Encoder;
use openh264_sys2::{ENCODER_OPTION_BITRATE, ENCODER_OPTION_MAX_BITRATE, SBitrateInfo, SPATIAL_LAYER_ALL};

/// False when the encoder refuses; then a new one is needed.
pub fn set(encoder: &mut Encoder, bitrate: u32) -> bool {
    let mut wanted = SBitrateInfo { iLayer: SPATIAL_LAYER_ALL, iBitrate: bitrate.min(i32::MAX as u32) as i32 };
    // SAFETY: both options read one SBitrateInfo, which lives until the calls return, and the encoder was initialised when it was
    // made. Nothing the crate keeps for itself depends on them.
    unsafe {
        let api = encoder.raw_api();
        // The most has to stay above the target at every moment. Without a limit of its own the answer to the second is of no interest.
        let set = api.set_option(ENCODER_OPTION_BITRATE, (&raw mut wanted).cast()) == 0;
        api.set_option(ENCODER_OPTION_MAX_BITRATE, (&raw mut wanted).cast());
        set
    }
}
