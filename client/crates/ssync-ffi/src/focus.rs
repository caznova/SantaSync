//! C5 session-local controls. IDs cross the ABI as canonical lowercase hex.
use crate::{Result, SsyncError, Vault};
pub use ssync_core::focus::ThumbnailResult;
pub use ssync_core::{NetworkClass, PolicyBlock, TimeWindow, TransferPolicy};

#[uniffi::remote(Record)]
struct ThumbnailResult {
    id: String,
    revision: u64,
    bytes: Option<Vec<u8>>,
    failed: bool,
}

#[uniffi::remote(Enum)]
enum NetworkClass {
    Unknown,
    Offline,
    Wifi,
    Lan,
    Cellular,
}
#[uniffi::remote(Enum)]
enum PolicyBlock {
    Paused,
    Network,
    Schedule,
}
#[uniffi::remote(Record)]
struct TimeWindow {
    start_minute: u16,
    end_minute: u16,
}
#[uniffi::remote(Record)]
struct TransferPolicy {
    paused: bool,
    wifi_lan_only: bool,
    windows: Vec<TimeWindow>,
}

#[uniffi::export]
impl Vault {
    pub fn set_active_folder(&self, folder: Option<String>) -> Result<()> {
        let folder = folder
            .map(|s| {
                let mut id = [0; 16];
                if s.bytes().any(|b| b.is_ascii_uppercase())
                    || hex::decode_to_slice(s, &mut id).is_err()
                {
                    return Err(SsyncError::InvalidArgument(
                        "expected 32 lowercase hex digits".into(),
                    ));
                }
                Ok(id)
            })
            .transpose()?;
        self.0.set_active_folder(folder)
    }

    pub fn begin_focus(&self) -> Result<String> {
        self.0.begin_focus()
    }

    pub fn replace_focus(
        &self,
        owner: String,
        revision: u64,
        folder: Option<String>,
        thumbnails: Vec<String>,
    ) -> Result<bool> {
        let folder = folder
            .map(|s| {
                let mut id = [0; 16];
                if s.bytes().any(|b| b.is_ascii_uppercase())
                    || hex::decode_to_slice(s, &mut id).is_err()
                {
                    return Err(SsyncError::InvalidArgument(
                        "expected 32 lowercase hex digits".into(),
                    ));
                }
                Ok(id)
            })
            .transpose()?;
        self.0.replace_focus(owner, revision, folder, thumbnails)
    }

    pub fn release_focus(&self, owner: String) -> Result<bool> {
        self.0.release_focus(owner)
    }

    pub fn thumbnail_step(&self, owner: String) -> Result<Vec<ThumbnailResult>> {
        self.0.thumbnail_step(owner)
    }

    pub fn thumbnail_step_budgeted(
        &self,
        owner: String,
        max_bytes: u64,
    ) -> Result<Vec<ThumbnailResult>> {
        self.0.thumbnail_step_budgeted(owner, max_bytes)
    }

    pub fn pin_foreground(&self, id: String) -> Result<bool> {
        self.0.pin_foreground(id)
    }

    pub fn active_folder(&self) -> Result<Option<String>> {
        Ok(self.0.active_folder()?.map(hex::encode))
    }

    pub fn set_transfer_policy(&self, policy: TransferPolicy) -> Result<()> {
        self.0.set_transfer_policy(policy)
    }

    pub fn set_network_class(&self, network: NetworkClass) -> Result<()> {
        self.0.set_network_class(network)
    }

    pub fn transfer_policy_block(&self) -> Result<Option<PolicyBlock>> {
        self.0.transfer_policy_block()
    }
}
