//! Mutation control for the suite: this fixture mistakes absent length for
//! zero, sends the wrong status for an unsupported transfer
//! coding, and increments stored bytes while claiming to reject content coding.
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
};

#[test]
fn suite_detects_wrong_unframed_responses_and_storage_side_effects() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let done = AtomicBool::new(false);
    let token = "x".repeat(40);
    std::thread::scope(|scope| {
        let mock=scope.spawn(|| {
            let mut stored=0;
            while let Ok((mut s,_))=listener.accept() {
                if done.load(Ordering::Acquire) {break;}
                let mut r=BufReader::new(&s); let mut line=String::new(); if r.read_line(&mut line).unwrap_or(0)==0 {continue;}
                let mut h=String::new(); let mut n=0; let mut auth=false; let mut coding=false;
                loop {h.clear(); if r.read_line(&mut h).unwrap()==0 || h=="\r\n" {break;}
                    let (key,val)=h.trim_end().split_once(':').unwrap(); let val=val.trim();
                    match key.to_ascii_lowercase().as_str() {
                        "content-length"=>n=val.parse().unwrap(), "authorization"=>auth=val==format!("Bearer {token}"),
                        "content-encoding"=>coding=true, _=>(),
                    }
                }
                r.read_exact(&mut vec![0;n]).unwrap();
                let mut fields=line.split_whitespace(); let method=fields.next().unwrap();let path=fields.next().unwrap();
                let (status,code)=match (method,path) {
                    ("GET","/v1/health")=>(200,""), _ if !auth=>(401,"unauthorized"), ("GET","/v1/stats"|"/v1/log/head")=>(200,""),
                    ("PUT"|"POST",_) if coding=>{stored+=1;(400,"bad_request")},
                    ("PUT"|"POST",_)=>(413,"too_large"), _=>(404,"not_found"),
                };
                let body=if method=="HEAD" {String::new()} else if status!=200 {format!(r#"{{"error":{{"code":"{code}","message":"fixture"}}}}"#)} else {
                    format!(r#"{{"protocol":1,"status":"ok","server_version":"fixture","seq":0,"blob_count":0,"blob_bytes":{stored},"vault_initialized":false,"log_head":0,"log_bytes":0}}"#)
                };
                let _=write!(s,"HTTP/1.1 {status} result\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
            }
        });
        let mut child = Command::new(env!("CARGO_BIN_EXE_ssync-conformance"))
            .args(["--url", &format!("http://{addr}"), "--token", &token])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut report = String::new();
        for line in BufReader::new(child.stdout.take().unwrap()).lines() {
            let line = line.unwrap();
            if line.contains("blob.unknown.get.404_not_found") {
                break;
            }
            report.push_str(&line);
            report.push('\n');
        }
        let _ = child.kill();
        child.wait().unwrap();
        done.store(true, Ordering::Release);
        let _ = TcpStream::connect(addr);
        mock.join().unwrap();
        for endpoint in ["vault", "blob", "missing", "log"] {
            assert!(
                report.contains(&format!("FAIL {endpoint}.no_content_length_or_te.411")),
                "{report}"
            );
        }
        assert!(report.contains("FAIL blob.other_transfer_coding"));
        assert!(report.contains("PASS blob.content_encoding.400_bad_request"));
        assert!(report.contains("PASS missing.content_encoding.400_bad_request"));
        assert!(report.contains("FAIL framing.rejected_writes_leave_storage_unchanged"));
    });
}
