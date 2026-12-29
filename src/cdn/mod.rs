//! Temporary CDN file-to-link hosting (`cdn`).

pub mod handle;
pub mod store;

#[cfg(feature = "testapi")]
pub use handle::{
    CdnEligibility, build_cdn_done_keyboard, build_cdn_url, check_cdn_eligibility,
    render_cdn_done_message, sanitize_cdn_filename,
};
pub use handle::{enter_cdn, handle_cdn_cancel, handle_cdn_file, handle_cdn_jobcancel};
pub use store::spawn_expiry_sweeper;
