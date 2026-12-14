//! The prompt's image admissibility check: the live `images.*` settings read
//! against the prompt's blocks (they act on the next prompt, like the other
//! live settings).

use std::sync::Arc;

use super::super::AcpModeState;

/// The base64 payload an image may carry under `images.autoResize`: the
/// CLI's `@file` limit, under the providers' 5 MB.
const MAX_IMAGE_BASE64_BYTES: usize = 4_500_000;
/// Absolute bounds that hold even with `images.autoResize` off: without
/// them a prompt could carry an unbounded number of arbitrarily large
/// images (memory grows with the frame, providers reject them anyway).
const MAX_IMAGE_COUNT: usize = 50;
const MAX_IMAGE_TOTAL_BASE64_BYTES: usize = 50_000_000;
const MAX_IMAGE_ABSOLUTE_BASE64_BYTES: usize = 20_000_000;

#[allow(clippy::cast_precision_loss)]
fn megabytes(bytes: usize) -> f64 {
    bytes as f64 / 1_000_000.0
}

/// The image admissibility check without reading settings files on an async worker:
/// the sizes are copied out, the settings read runs on the blocking pool,
/// and callers holding a state lock never stall it on file IO.
pub(crate) async fn image_refusal_async(
    mode: &AcpModeState,
    images: &[super::super::types::ImageBlock],
) -> Option<String> {
    if images.is_empty() {
        return None;
    }
    let sizes: Vec<usize> = images.iter().map(|image| image.data.len()).collect();
    let cwd = Arc::clone(&mode.actual_cwd);
    let agent_dir = Arc::clone(&mode.agent_dir);
    // A failed blocking task refuses nothing extra beyond the pure size
    // bounds, which are re-checked below on the sizes alone.
    let read = tokio::task::spawn_blocking(move || {
        let settings =
            uh_core::settings::SettingsManager::create(cwd.as_path(), agent_dir.as_path());
        (
            settings.get_block_images(),
            settings.get_image_auto_resize(),
        )
    })
    .await
    .ok();
    if sizes.len() > MAX_IMAGE_COUNT {
        return Some(format!(
            "Too many images: {MAX_IMAGE_COUNT} at most in one prompt."
        ));
    }
    let total: usize = sizes.iter().sum();
    if total > MAX_IMAGE_TOTAL_BASE64_BYTES {
        return Some(format!(
            "The images are {:.1} MB once encoded in total, over the {:.1} MB limit: send fewer or smaller images.",
            megabytes(total),
            megabytes(MAX_IMAGE_TOTAL_BASE64_BYTES)
        ));
    }
    let largest = sizes.iter().copied().max()?;
    if largest > MAX_IMAGE_ABSOLUTE_BASE64_BYTES {
        return Some(format!(
            "An image is {:.1} MB once encoded, over the {:.1} MB limit: shrink it before sending.",
            megabytes(largest),
            megabytes(MAX_IMAGE_ABSOLUTE_BASE64_BYTES)
        ));
    }
    let (blocked, auto_resize) = read?;
    if blocked {
        return Some(
            "Images are blocked: turn off \"Block images\" in the settings to send them."
                .to_string(),
        );
    }
    if auto_resize && largest > MAX_IMAGE_BASE64_BYTES {
        return Some(format!(
            "An image is {:.1} MB once encoded, over the {:.1} MB limit: shrink it, or turn off \"Shrink large images\" in the settings to send it as it is.",
            megabytes(largest),
            megabytes(MAX_IMAGE_BASE64_BYTES)
        ));
    }
    None
}
