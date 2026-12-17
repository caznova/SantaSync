//! Opt-in integration test bridge. The hook is local to the RPC worker thread.
use anyhow::{Result, bail};
use ssync_net::dial_fixture::{Stage, stall_next};
use std::{fs, net::SocketAddr, path::PathBuf, sync::mpsc, thread, time::Duration};

pub(crate) fn arm() -> Result<()> {
    let Some(dir) = std::env::var_os("SSYNC_MAC_TEST_DIAL_DIR") else {
        return Ok(());
    };
    let dir = PathBuf::from(dir);
    let stage = match fs::read_to_string(dir.join("stage"))?.as_str() {
        "resolve" => Stage::Resolve,
        "connect" => Stage::Connect,
        _ => bail!("invalid dial stage"),
    };
    let (tx, rx) = mpsc::channel::<Option<SocketAddr>>();
    let (release, wait) = mpsc::channel();
    thread::spawn(move || {
        if let Ok(source) = rx.recv_timeout(Duration::from_secs(8)) {
            fs::write(
                dir.join("entered.tmp"),
                source.map_or_else(|| "resolve".into(), |a| a.to_string()),
            )
            .unwrap();
            fs::rename(dir.join("entered.tmp"), dir.join("entered")).unwrap();
            // Only the parent may open the gate. A timeout must never look like
            // a successful drain. Connect drops its receiver on cancellation;
            // the detached resolver must still be waiting for this signal.
            let deadline = std::time::Instant::now() + Duration::from_secs(8);
            while !dir.join("release").exists() {
                if std::time::Instant::now() >= deadline {
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
            if release.send(()).is_err() && stage == Stage::Resolve {
                return;
            }
            if matches!(
                rx.recv_timeout(Duration::from_secs(2)),
                Err(mpsc::RecvTimeoutError::Disconnected)
            ) {
                fs::write(dir.join("drained"), []).unwrap();
            }
        }
    });
    stall_next(stage, tx, wait);
    Ok(())
}
