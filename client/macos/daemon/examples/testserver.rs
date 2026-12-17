//! Dev-only: runs Core's in-process test server for the Swift end-to-end test. Prints
//! `url token` on one line, serves until stdin closes.
use std::io::{Read, Write};
fn main() {
    let s = ssync_testserver::TestServer::start().unwrap();
    println!("{} {}", s.url(), ssync_testserver::TEST_TOKEN);
    std::io::stdout().flush().unwrap();
    let _ = std::io::stdin().read(&mut [0; 1]);
}
