//! One-shot, caller-thread-local fixture for lifecycle tests in ssync-core.
use std::{
    cell::Cell,
    net::SocketAddr,
    sync::mpsc::{Receiver, Sender},
    time::Duration,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stage {
    Resolve,
    Connect,
}
pub(crate) struct Hook {
    stage: Stage,
    entered: Sender<Option<SocketAddr>>,
    release: Receiver<()>,
}
thread_local! { static NEXT: Cell<Option<Hook>> = const { Cell::new(None) }; }
pub fn stall_next(stage: Stage, entered: Sender<Option<SocketAddr>>, release: Receiver<()>) {
    NEXT.set(Some(Hook {
        stage,
        entered,
        release,
    }));
}
pub(crate) fn take() -> Option<Hook> {
    NEXT.take()
}
impl Hook {
    pub(crate) fn resolver(hook: &mut Option<Self>) -> Option<Self> {
        hook.take_if(|hook| hook.stage == Stage::Resolve)
    }
    pub(crate) fn wait_for_release(&self) {
        self.entered.send(None).unwrap();
        self.release.recv_timeout(Duration::from_secs(10)).unwrap();
    }
    pub(crate) async fn pending_connect(self, socket: &tokio::net::TcpSocket) {
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        self.entered
            .send(Some(socket.local_addr().unwrap()))
            .unwrap();
        std::future::pending::<()>().await;
    }
}
