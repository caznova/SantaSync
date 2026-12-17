//! A supervisor may leave a blocking stderr pipe connected without draining it.
//! Neither an I/O error nor a writer stuck in the kernel owns a request/DB job.
use std::{
    fmt,
    io::{self, Write},
    sync::{OnceLock, mpsc},
    time::Duration,
};
use tokio::sync::oneshot;

enum Message {
    Line(String),
    Drained(oneshot::Sender<()>),
}
static LOG: OnceLock<Option<mpsc::SyncSender<Message>>> = OnceLock::new();

pub(super) fn line(args: fmt::Arguments<'_>) {
    let tx = LOG.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel(256);
        std::thread::Builder::new()
            .name("ssync-stderr".into())
            .spawn(move || {
                for message in rx {
                    match message {
                        Message::Line(line) => {
                            let _ = writeln!(io::stderr().lock(), "{line}");
                        }
                        Message::Drained(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            })
            .ok()?;
        Some(tx)
    });
    if let Some(tx) = tx {
        let _ = tx.try_send(Message::Line(args.to_string()));
    }
}

// After the last request and database close, deliver buffered diagnostics to
// a working destination, but never require a stalled reader to allow exit.
pub(super) async fn finish() {
    if let Some(Some(tx)) = LOG.get() {
        let (done, ack) = oneshot::channel();
        if tx.try_send(Message::Drained(done)).is_ok() {
            let _ = tokio::time::timeout(Duration::from_millis(250), ack).await;
        }
    }
}
