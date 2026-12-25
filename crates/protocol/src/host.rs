//! What kind of host a document describes, when it is not the computer Spectra runs on.

use serde::Serialize;

/// A phone.
pub const HOST_KIND_MOBILE: &str = "mobile";

pub const MOBILE_OS_ANDROID: &str = "android";
pub const MOBILE_OS_IOS: &str = "ios";

/// Attached to the computer that runs Spectra, with nothing installed on the phone.
pub const ATTACHMENT_TETHERED: &str = "tethered";
/// The phone runs the Spectra Mobile app, which reports for itself.
pub const ATTACHMENT_APP: &str = "app";

/// The host a document describes. It carries no serial number or UDID: whoever hands over the
/// document says which phone it came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Default)]
pub struct HostInfo {
    /// [`HOST_KIND_MOBILE`].
    pub kind: String,
    /// The phone's own OS: [`MOBILE_OS_ANDROID`] or [`MOBILE_OS_IOS`].
    pub os: String,
    /// The model as the phone reports it (`Pixel 9`, `iPhone17,1`).
    pub model: String,
    /// [`ATTACHMENT_TETHERED`] or [`ATTACHMENT_APP`].
    pub attachment: String,
}

impl HostInfo {
    pub fn mobile(os: &str, model: &str, attachment: &str) -> HostInfo {
        HostInfo { kind: HOST_KIND_MOBILE.into(), os: os.into(), model: model.into(), attachment: attachment.into() }
    }

    /// The reason the host is malformed; the document holding it picks the error code.
    pub(crate) fn check(&self) -> Result<(), String> {
        if self.kind != HOST_KIND_MOBILE {
            return Err(format!("unknown host kind {:?}", self.kind));
        }
        if !matches!(self.os.as_str(), MOBILE_OS_ANDROID | MOBILE_OS_IOS) {
            return Err(format!("invalid mobile host os {:?}", self.os));
        }
        if self.model.is_empty() {
            return Err("mobile host model is required".to_string());
        }
        if !matches!(self.attachment.as_str(), ATTACHMENT_TETHERED | ATTACHMENT_APP) {
            return Err(format!("invalid mobile host attachment {:?}", self.attachment));
        }
        Ok(())
    }
}
