//! Deterministic schedules at the end()/snapshot boundary; no sleeps or network.
use super::*;
use std::{
    cell::{Cell, RefCell},
    sync::mpsc,
};

thread_local! {
    static RETIRE_AFTER_END: Cell<bool> = const { Cell::new(false) };
    static RETIRE_BEFORE_SEND: Cell<bool> = const { Cell::new(false) };
    static DISPATCH_SCHEDULE: RefCell<Option<std::sync::Arc<DispatchSchedule>>> = const { RefCell::new(None) };
    static REPLIES: RefCell<Option<Vec<Value>>> = const { RefCell::new(None) };
}

pub(super) fn after_end(lane: &rpc::durable::DurableLane) {
    RETIRE_AFTER_END.with(|flag| {
        if flag.replace(false) {
            // end() already observed a pending control. Lifecycle retirement now
            // wins before the interrupted branch can read its job snapshot.
            if let Some(id) = lane.retire() {
                let _ = reply(id, Err(ssync_core::SsyncError::Cancelled.into()));
            }
        }
    });
}

pub(super) fn capture_reply(reply: &Value) -> bool {
    REPLIES.with_borrow_mut(|replies| match replies {
        Some(replies) => {
            replies.push(reply.clone());
            true
        }
        None => false,
    })
}

fn interrupted_snapshot_failure(retire: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let worker = rpc::Daemon::open(&tmp.path().join("state")).unwrap();
    let lane = worker.durable_lane();
    lane.reserve(1).unwrap();
    let (tx, rx) = mpsc::channel();
    for (id, method) in [
        (2, "transfer_cancel"),
        (3, "transfer_remove"),
        (4, "transfer_resume"),
    ] {
        lane.interrupt_for_control().unwrap();
        tx.send(Request {
            id,
            method: method.into(),
            params: json!({"job_id":1}),
        })
        .unwrap();
    }
    // A second run cannot be reserved while run 1 is active. Enqueue it only
    // after that run settles, exactly as forward_durable() does.
    let (done_tx, done_rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        REPLIES.with_borrow_mut(|r| *r = Some(Vec::new()));
        RETIRE_AFTER_END.with(|flag| flag.set(retire));
        let result = (|| -> Result<()> {
            // Pending controls cancel begin()'s token. The unconfigured vault
            // makes run() fail without I/O; end() reports interrupted=true.
            drive(
                &worker,
                &lane,
                rpc::durable::Parked {
                    reply_id: 1,
                    max: 4,
                    seen_done: HashSet::new(),
                    done: 0,
                },
            )?;
            if !retire {
                // A jobs() error must release active admission, not leave busy.
                lane.reserve(6)?;
                lane.leave();
                lane.reserve(5)?;
                tx.send(request(5, "transfer_run_queue"))?;
            }
            drop(tx);
            durable_lane(worker, lane, rx)
        })();
        let replies = REPLIES.with_borrow_mut(|r| r.take().unwrap());
        done_tx.send((result, replies)).unwrap();
    });
    let (result, replies) = done_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("lane must finish draining, not hang");
    handle.join().unwrap();
    result.expect("snapshot failure must not terminate the lane");
    assert_eq!(
        replies
            .iter()
            .map(|r| r["id"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        if retire {
            vec![1, 2, 3, 4]
        } else {
            vec![1, 2, 3, 4, 5]
        }
    );
    for reply in replies {
        assert_eq!(reply["ok"], false);
        assert_eq!(
            reply["error"]["code"],
            if retire {
                "cancelled"
            } else {
                "not_configured"
            }
        );
    }
}

#[test]
fn retirement_after_end_replies_to_run_and_all_queued_controls() {
    interrupted_snapshot_failure(true);
}

#[test]
fn snapshot_error_releases_run_and_keeps_lane_alive() {
    interrupted_snapshot_failure(false);
}

pub(super) fn before_send(lane: &rpc::durable::DurableLane) {
    RETIRE_BEFORE_SEND.with(|flag| {
        if flag.replace(false) {
            reply(
                lane.retire().unwrap(),
                Err(ssync_core::SsyncError::Cancelled.into()),
            )
            .unwrap();
        }
    });
}

// Force a run queued in the RPC FIFO to reserve on the fresh lane *after*
// dispatch's first retirement. Hold its receiver until post-barrier cleanup.
pub(super) struct DispatchSchedule {
    cancelled: std::sync::Barrier,
    queued: std::sync::Mutex<Option<(rpc::durable::DurableLane, mpsc::Receiver<Request>)>>,
}
impl DispatchSchedule {
    pub(super) fn before_forward(
        &self,
        worker: &rpc::Daemon,
        sender: &mut Option<(rpc::durable::DurableLane, mpsc::Sender<Request>)>,
    ) {
        self.cancelled.wait();
        let lane = worker.durable_lane();
        let (tx, rx) = mpsc::channel();
        *sender = Some((lane.clone(), tx));
        *self.queued.lock().unwrap() = Some((lane, rx));
    }
    pub(super) fn after_cancel(&self) {
        self.cancelled.wait();
    }
}
pub(super) fn dispatch_schedule() -> Option<std::sync::Arc<DispatchSchedule>> {
    DISPATCH_SCHEDULE.with_borrow(|s| s.clone())
}

#[test]
fn lock_and_shutdown_settle_run_admitted_during_barrier_once() {
    for action in ["lock", "shutdown"] {
        let tmp = tempfile::tempdir().unwrap();
        let mut worker = rpc::Daemon::open(&tmp.path().join("state")).unwrap();
        let schedule = std::sync::Arc::new(DispatchSchedule {
            cancelled: std::sync::Barrier::new(2),
            queued: Default::default(),
        });
        DISPATCH_SCHEDULE.with_borrow_mut(|s| *s = Some(schedule.clone()));
        let (tx, rx) = mpsc::channel();
        for (id, method) in [(10, "transfer_run_queue"), (11, action)] {
            tx.send(Zeroizing::new(
                serde_json::to_vec(&json!({"id":id,"method":method,"params":{}})).unwrap(),
            ))
            .unwrap();
        }
        drop(tx);
        let replies = captured(|| {
            dispatch(&mut worker, rx).unwrap();
            let (lane, rx) = schedule.queued.lock().unwrap().take().unwrap();
            assert!(lane.is_retired());
            durable_lane(worker, lane, rx).unwrap();
        });
        DISPATCH_SCHEDULE.with_borrow_mut(|s| *s = None);
        assert_eq!(replies.len(), 2, "{replies:?}");
        assert_cancelled_once(&replies[..1], &[10]);
        assert_eq!(replies[1]["id"], 11);
        assert_eq!(replies[1]["ok"], true);
    }
}

#[test]
fn failed_send_claims_run_reply_once_with_or_without_retirement() {
    for retire_first in [false, true] {
        for method in ["transfer_run_queue", "transfer_enqueue"] {
            let tmp = tempfile::tempdir().unwrap();
            let worker = rpc::Daemon::open(&tmp.path().join("state")).unwrap();
            let lane = worker.durable_lane();
            let (tx, rx) = mpsc::channel();
            drop(rx);
            let mut sender = Some((lane.clone(), tx));
            let replies = captured(|| {
                if method != "transfer_run_queue" {
                    lane.reserve(9).unwrap();
                }
                RETIRE_BEFORE_SEND.with(|f| f.set(retire_first));
                forward_durable(&worker, &mut sender, request(10, method)).unwrap();
            });
            assert!(sender.is_none());
            assert_cancelled_once(
                &replies,
                if method == "transfer_run_queue" {
                    &[10]
                } else {
                    &[9, 10]
                },
            );
        }
    }
}

fn request(id: u64, method: &str) -> Request {
    Request {
        id,
        method: method.into(),
        params: json!({}),
    }
}

fn captured(f: impl FnOnce()) -> Vec<Value> {
    REPLIES.with_borrow_mut(|r| *r = Some(Vec::new()));
    f();
    REPLIES.with_borrow_mut(|r| r.take().unwrap())
}

fn assert_cancelled_once(replies: &[Value], ids: &[u64]) {
    assert_eq!(
        replies
            .iter()
            .map(|r| r["id"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        ids
    );
    for r in replies {
        assert_eq!(r["ok"], false, "{r}");
        assert_eq!(r["error"]["code"], "cancelled", "{r}");
    }
}

#[test]
fn reserved_run_retired_before_queue_pop_replies_once() {
    let tmp = tempfile::tempdir().unwrap();
    let worker = rpc::Daemon::open(&tmp.path().join("state")).unwrap();
    let lane = worker.durable_lane();
    let (tx, rx) = mpsc::channel();
    let mut sender = Some((lane.clone(), tx));
    let replies = captured(|| {
        forward_durable(&worker, &mut sender, request(10, "transfer_run_queue")).unwrap();
        forward_durable(&worker, &mut sender, request(11, "transfer_enqueue")).unwrap();
        reply(
            lane.retire().unwrap(),
            Err(ssync_core::SsyncError::Cancelled.into()),
        )
        .unwrap();
        drop(sender);
        durable_lane(worker, lane, rx).unwrap();
    });
    assert_cancelled_once(&replies, &[10, 11]);
}

#[test]
fn cleanup_settles_active_run_for_reset_lock_and_shutdown() {
    for action in ["reset", "lock", "shutdown"] {
        let tmp = tempfile::tempdir().unwrap();
        let mut worker = rpc::Daemon::open(&tmp.path().join("state")).unwrap();
        let lane = worker.durable_lane();
        lane.reserve(10).unwrap();
        let token = lane.begin();
        let replies = captured(|| {
            worker.call(action, &mut json!({})).unwrap();
            assert!(token.is_cancelled());
            lane.finish(10, || reply(10, Ok(json!({})))).unwrap();
            worker.cleanup(true).unwrap();
        });
        assert_cancelled_once(&replies, &[10]);
    }
}
