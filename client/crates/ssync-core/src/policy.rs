//! Session-local network admission. The host reports connectivity; daily windows
//! use UTC wall time (not monotonic time). Bandwidth pacing lives in `transfer`.
//! No worker, timer, plaintext settings file, or implicit network probe is created.
use crate::{Request, Result, SsyncError, Vault};
use std::{
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetworkClass {
    #[default]
    Unknown,
    Offline,
    Wifi,
    Lan,
    Cellular,
}

/// Half-open daily UTC window, in minutes since midnight. `end_minute` may
/// be 1440. Start > end crosses midnight; equal endpoints are invalid (use
/// 0..1440 for all day). An empty list of windows means unrestricted hours.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimeWindow {
    pub start_minute: u16,
    pub end_minute: u16,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TransferPolicy {
    pub paused: bool,
    pub wifi_lan_only: bool,
    pub windows: Vec<TimeWindow>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyBlock {
    Paused,
    Network,
    Schedule,
}

impl TransferPolicy {
    pub fn validate(&self) -> Result<()> {
        if self.windows.len() > 32
            || self.windows.iter().any(|w| {
                w.start_minute >= 1440 || w.end_minute > 1440 || w.start_minute == w.end_minute
            })
        {
            return Err(SsyncError::InvalidArgument(
                "invalid UTC transfer windows".into(),
            ));
        }
        Ok(())
    }

    /// Pure admission decision. Invalid time fails closed for scheduled work.
    /// Priority never bypasses this gate. Unknown connectivity is permitted
    /// only when the Wi-Fi/LAN restriction is disabled.
    pub fn blocked(&self, network: NetworkClass, utc_minute: Option<u16>) -> Option<PolicyBlock> {
        if self.paused {
            return Some(PolicyBlock::Paused);
        }
        if network == NetworkClass::Offline
            || (self.wifi_lan_only && !matches!(network, NetworkClass::Wifi | NetworkClass::Lan))
        {
            return Some(PolicyBlock::Network);
        }
        if !self.windows.is_empty()
            && !utc_minute.filter(|m| *m < 1440).is_some_and(|m| {
                self.windows.iter().any(|w| {
                    if w.start_minute < w.end_minute {
                        m >= w.start_minute && m < w.end_minute
                    } else {
                        m >= w.start_minute || m < w.end_minute
                    }
                })
            })
        {
            return Some(PolicyBlock::Schedule);
        }
        None
    }
}

#[derive(Default)]
pub(crate) struct State {
    pub policy: TransferPolicy,
    pub network: NetworkClass,
}
impl State {
    fn blocked(&self) -> Option<PolicyBlock> {
        let minute = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|d| ((d.as_secs() / 60) % 1440) as u16);
        self.policy.blocked(self.network, minute)
    }
}

/// Wait for the endpoint/credential's shared server admission floor before a
/// newly dispatched upload. Poll in short slices so lock and cancellation stay
/// responsive. A write already in flight when a peer publishes a floor cannot
/// be recalled; every later dispatch observes it here.
pub(crate) fn wait_upload_admission(
    vault: &Vault,
    request: &Request,
    cancel: &crate::CancelToken,
) -> crate::Result<()> {
    loop {
        cancel.check()?;
        vault.resume(request).map(drop)?;
        vault.admit_transfer(request)?;
        let left = request
            .remote
            .upload_admission()
            .map_or(Duration::ZERO, |floor| floor.remaining());
        if left.is_zero() {
            return Ok(());
        }
        thread::sleep(left.min(Duration::from_millis(50)));
    }
}

impl Vault {
    /// Session-scoped; reset by lock/reset. Reapply saved settings after unlock
    /// before starting workers. Invalid input leaves the previous policy intact.
    pub fn set_transfer_policy(&self, policy: TransferPolicy) -> Result<()> {
        let mut g = self.unlocked()?;
        policy.validate()?;
        g.policy.policy = policy;
        Ok(())
    }

    pub fn set_network_class(&self, network: NetworkClass) -> Result<()> {
        self.unlocked()?.policy.network = network;
        Ok(())
    }

    pub fn transfer_policy_block(&self) -> Result<Option<PolicyBlock>> {
        Ok(self.unlocked()?.policy.blocked())
    }

    /// Check only before dispatch, not after a reply: a newly blocked policy
    /// must not discard a fully received, authenticated blob or its progress.
    pub(crate) fn admit_transfer(&self, request: &Request) -> Result<()> {
        if self.resume(request)?.policy.blocked().is_some() {
            Err(SsyncError::PolicyBlocked)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_windows_are_half_open_and_wrap_midnight() {
        let p = TransferPolicy {
            windows: vec![TimeWindow {
                start_minute: 1380,
                end_minute: 60,
            }],
            ..Default::default()
        };
        p.validate().unwrap();
        for m in [0, 59, 1380, 1439] {
            assert_eq!(p.blocked(NetworkClass::Wifi, Some(m)), None);
        }
        for m in [60, 1379, 1440] {
            assert_eq!(
                p.blocked(NetworkClass::Wifi, Some(m)),
                Some(PolicyBlock::Schedule)
            );
        }
        assert_eq!(
            p.blocked(NetworkClass::Wifi, None),
            Some(PolicyBlock::Schedule)
        );
        let all_day = TransferPolicy {
            windows: vec![TimeWindow {
                start_minute: 0,
                end_minute: 1440,
            }],
            ..Default::default()
        };
        for m in 0..1440 {
            assert_eq!(all_day.blocked(NetworkClass::Lan, Some(m)), None);
        }
    }

    #[test]
    fn policy_network_pause_and_validation() {
        let mut p = TransferPolicy {
            wifi_lan_only: true,
            ..Default::default()
        };
        for n in [
            NetworkClass::Unknown,
            NetworkClass::Offline,
            NetworkClass::Cellular,
        ] {
            assert_eq!(p.blocked(n, Some(0)), Some(PolicyBlock::Network));
        }
        for n in [NetworkClass::Wifi, NetworkClass::Lan] {
            assert_eq!(p.blocked(n, Some(0)), None);
        }
        p.paused = true;
        assert_eq!(
            p.blocked(NetworkClass::Wifi, Some(0)),
            Some(PolicyBlock::Paused)
        );
        for (start_minute, end_minute) in [(0, 0), (1440, 1), (1, 1441)] {
            p.windows = vec![TimeWindow {
                start_minute,
                end_minute,
            }];
            assert!(p.validate().is_err());
        }
        p.windows = vec![
            TimeWindow {
                start_minute: 1,
                end_minute: 2
            };
            33
        ];
        assert!(p.validate().is_err());
    }
}
