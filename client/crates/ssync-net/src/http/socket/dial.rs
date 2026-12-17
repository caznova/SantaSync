//! Pre-registration work for an exchange owned by a disposable session.
use super::{Pool, h2};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::{
    io,
    net::TcpStream,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{net::TcpSocket, sync::Semaphore};
use ureq::http::Uri;

// getaddrinfo cannot be interrupted portably. Never give it a session, socket,
// request or continuation. Bound outstanding OS lookups even across retirements;
// dropping the receiver discards a late answer without starting a connect.
async fn resolve(
    host: String,
    port: u16,
    #[cfg(feature = "async-fixture")] stall: Option<crate::dial_fixture::Hook>,
) -> io::Result<Vec<SocketAddr>> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    static SLOTS: Semaphore = Semaphore::const_new(8);
    let slot = SLOTS
        .acquire()
        .await
        .expect("resolver semaphore never closes");
    // Dropping the set aborts a queued lookup that hasn't entered libc yet.
    let mut lookup = tokio::task::JoinSet::new();
    lookup.spawn_blocking(move || {
        let _slot = slot;
        #[cfg(feature = "async-fixture")]
        if let Some(gate) = &stall {
            gate.wait_for_release();
        }
        (host.as_str(), port)
            .to_socket_addrs()
            .map(|it| it.collect())
    });
    lookup.join_next().await.expect("one resolver job")?
}

pub(super) fn connect(
    pool: &Pool,
    uri: &Uri,
    deadline: Instant,
    stop: Arc<crate::TransportInterrupt>,
) -> Result<(TcpStream, Instant), ureq::Error> {
    let host = uri
        .host()
        .ok_or(ureq::Error::HostNotFound)?
        .trim_matches(['[', ']'])
        .to_owned();
    let port = uri
        .port_u16()
        .unwrap_or(if uri.scheme_str() == Some("https") {
            443
        } else {
            80
        });
    let resolve_budget = pool.config.timeouts().resolve.unwrap_or(Duration::MAX);
    let connect_budget = pool
        .config
        .timeouts()
        .connect
        .unwrap_or(Duration::from_secs(30));
    let remaining = || deadline.saturating_duration_since(Instant::now());
    #[cfg(feature = "async-fixture")]
    let mut stall = crate::dial_fixture::take();
    Ok(h2::wait(remaining(), async move {
        let work = async {
            let addrs = tokio::time::timeout(
                resolve_budget.min(deadline.saturating_duration_since(Instant::now())),
                resolve(
                    host,
                    port,
                    #[cfg(feature = "async-fixture")]
                    crate::dial_fixture::Hook::resolver(&mut stall),
                ),
            )
            .await
            .map_err(|_| io::ErrorKind::TimedOut)??;
            let end = deadline.min(Instant::now() + connect_budget);
            for addr in addrs {
                let socket = if addr.is_ipv4() {
                    TcpSocket::new_v4()
                } else {
                    TcpSocket::new_v6()
                }?;
                #[cfg(feature = "async-fixture")]
                if let Some(gate) = stall.take() {
                    gate.pending_connect(&socket).await;
                }
                if let Ok(tcp) = tokio::time::timeout_at(end.into(), socket.connect(addr))
                    .await
                    .map_err(|_| io::ErrorKind::TimedOut)?
                {
                    let tcp = tcp.into_std()?;
                    tcp.set_nonblocking(false)?;
                    return Ok((tcp, end));
                }
            }
            Err(io::ErrorKind::NotConnected.into())
        };
        tokio::select! { biased; err = stop.retired() => Err(err), result = work => result }
    })?)
}
