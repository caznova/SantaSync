#![forbid(unsafe_code)]

mod batch;
mod blobs;
mod client;
mod framing;
mod log;
mod raw;
mod vault;
mod wire;

use anyhow::{Result, ensure};
use clap::Parser;
use client::{Client, JSON, OCTETS, equal, number};
use std::{fmt::Display, process::ExitCode, sync::Barrier, thread};
use wire::{blob_id, random_bytes, record_id};

#[derive(Parser)]
#[command(
    about = "Check the sSync v1 HTTP contract (writes persistent test data; use a dedicated vault)"
)]
struct Args {
    /// Server origin, e.g. http://127.0.0.1:8787
    #[arg(long)]
    url: String,
    #[arg(long)]
    token: String,
    /// Also require an initially empty server
    #[arg(long)]
    fresh: bool,
}

#[derive(Default)]
struct Checks {
    passed: usize,
    failed: usize,
}

impl Checks {
    fn check<T>(&mut self, name: impl Display, f: impl FnOnce() -> Result<T>) -> Option<T> {
        match f() {
            Ok(x) => {
                println!("PASS {name}");
                self.passed += 1;
                Some(x)
            }
            Err(err) => {
                let detail = format!("{err:#}").replace(['\r', '\n'], " ");
                if detail.starts_with("expected ") && detail.contains(", got ") {
                    println!("FAIL {name}: {detail}");
                } else {
                    println!("FAIL {name}: expected {name} to hold, got {detail}");
                }
                self.failed += 1;
                None
            }
        }
    }
}

fn parallel<T: Send>(n: usize, f: impl Fn(usize) -> Result<T> + Sync) -> Result<Vec<T>> {
    let gate = Barrier::new(n);
    thread::scope(|s| {
        let jobs: Vec<_> = (0..n)
            .map(|i| {
                s.spawn({
                    let gate = &gate;
                    let f = &f;
                    move || {
                        gate.wait();
                        f(i)
                    }
                })
            })
            .collect();
        jobs.into_iter()
            .map(|j| {
                j.join()
                    .map_err(|_| anyhow::anyhow!("expected worker response, got worker panic"))?
            })
            .collect()
    })
}

fn transport(c: &Client, t: &mut Checks) {
    let health = || {
        c.send("GET", "/health", &[], None, &[])?
            .fields(200, &["status", "protocol"])
    };
    t.check("health.no_auth.status_ok", || {
        equal(Some("ok"), health()?["status"].as_str())
    });
    t.check("health.protocol_is_one", || {
        equal(1, number(&health()?, "protocol")?)
    });
    t.check("route.unknown.404_not_found", || {
        c.get("/unknown-conformance-route")?.error(404, "not_found")
    });
    let bytes = random_bytes(48);
    let path = format!("/blobs/{}", blob_id(&bytes));
    let wrong = format!("{}{}", record_id(), record_id());
    let rid = record_id();
    for (label, method, path, headers, body) in [
        ("stats", "GET", "/stats", vec![], &[][..]),
        ("blob.get", "GET", &path, vec![], &[]),
        ("blob.head", "HEAD", &path, vec![], &[]),
        (
            "blob.put",
            "PUT",
            &path,
            vec![("content-type", OCTETS)],
            bytes.as_slice(),
        ),
        (
            "blob.missing",
            "POST",
            "/blobs/missing",
            vec![("content-type", JSON)],
            br#"{"ids":[]}"#,
        ),
        ("vault.get", "GET", "/vault", vec![], &[]),
        (
            "vault.put",
            "PUT",
            "/vault",
            vec![("content-type", OCTETS), ("if-none-match", "*")],
            &bytes,
        ),
        ("log.get", "GET", "/log", vec![], &[]),
        (
            "log.append",
            "POST",
            "/log",
            vec![("content-type", OCTETS), ("x-ssync-record-id", &rid)],
            &bytes,
        ),
        ("log.head", "GET", "/log/head", vec![], &[]),
        (
            "log.wait",
            "GET",
            "/log/wait?after=0&timeout_s=1",
            vec![],
            &[],
        ),
    ] {
        for (kind, bearer) in [("missing", None), ("wrong", Some(wrong.as_str()))] {
            t.check(
                format!("auth.{label}.{kind}_token.401_unauthorized"),
                || {
                    let r = if matches!(method, "GET" | "HEAD") {
                        c.send(method, path, &headers, bearer, &[])?
                    } else {
                        c.send(method, path, &headers, bearer, body)?
                    };
                    if method == "HEAD" {
                        r.status(401)
                    } else {
                        r.error(401, "unauthorized").map(drop)
                    }
                },
            );
        }
    }
    t.check("stats.protocol_is_one", || {
        equal(1, number(&c.stats()?, "protocol")?)
    });
    t.check("stats.server_version", || {
        let s = c.stats()?;
        ensure!(
            s["server_version"].as_str().is_some_and(|v| !v.is_empty()),
            "expected nonempty server_version, got {:?}",
            s["server_version"]
        );
        Ok(())
    });
    t.check("stats.vault_initialized_matches_get", || {
        let r = c.get("/vault")?;
        ensure!(
            matches!(r.status, 200 | 404),
            "expected vault 200 or 404, got {}",
            r.status
        );
        equal(
            Some(r.status == 200),
            c.stats()?["vault_initialized"].as_bool(),
        )
    });
    t.check("stats.log_head_matches_head", || {
        equal(c.head()?, number(&c.stats()?, "log_head")?)
    });
}

fn empty_server(c: &Client, t: &mut Checks) {
    for key in ["blob_count", "blob_bytes", "log_head", "log_bytes"] {
        t.check(format!("fresh.stats.{key}_zero"), || {
            equal(0, number(&c.stats()?, key)?)
        });
    }
    t.check("fresh.stats.vault_uninitialized", || {
        equal(Some(false), c.stats()?["vault_initialized"].as_bool())
    });
    t.check("fresh.vault.404_not_found", || {
        c.get("/vault")?.error(404, "not_found")
    });
    t.check("fresh.log.head_zero", || equal(0, c.head()?));
    t.check("fresh.log.empty_frames", || {
        let r = c.get("/log")?;
        r.status(200)?;
        r.media(client::FRAMES)?;
        equal("0", r.header("x-ssync-head-seq")?)?;
        equal(0, r.body.len())
    });
}

fn main() -> ExitCode {
    let args = Args::parse();
    let c = match Client::new(&args.url, args.token) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Invalid configuration: {e:#}");
            return ExitCode::from(2);
        }
    };
    let mut t = Checks::default();
    if args.fresh {
        empty_server(&c, &mut t);
        if t.failed != 0 {
            eprintln!("--fresh refused: could not establish an empty vault; no writes sent");
            return ExitCode::FAILURE;
        }
        t.check("fresh.log.no_vault.404_not_found", || {
            c.upload(
                "POST",
                "/log",
                &[("x-ssync-record-id", &record_id())],
                OCTETS,
                b"record",
            )?
            .error(404, "not_found")
        });
        t.check("fresh.log.no_vault.nothing_stored", || equal(0, c.head()?));
        t.check("fresh.log.delete_existing_path.404_not_found", || {
            c.read("DELETE", "/log", &[])?.error(404, "not_found")
        });
    }
    transport(&c, &mut t);
    framing::run(&c, &mut t);
    blobs::run(&c, &mut t);
    batch::run(&c, &mut t);
    vault::run(&c, &mut t, args.fresh);
    framing::early_replies(&c, &mut t);
    log::run(&c, &mut t, args.fresh);
    println!(
        "{} passed, {} failed, {} total",
        t.passed,
        t.failed,
        t.passed + t.failed
    );
    if t.failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
