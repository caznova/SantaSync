//! Loopback peer for the host JVM binding test. No writer/server code in the cdylib.
use image::{Rgb, RgbImage};
use ssync_net::{GcMode, StorageFeatures};
use ssync_testserver::{TEST_TOKEN, TestServer};
use ssync_writer::{ImportOptions, Writer};
use std::{
    error::Error,
    fs,
    io::{self, Write},
};

fn main() -> Result<(), Box<dyn Error>> {
    let tmp = tempfile::tempdir()?;
    let server = TestServer::start()?;
    // Separate create-only fixture for the mutation contract. Preserve the four-line
    // handshake of the prepopulated reader/JVM fixture.
    if std::env::args().nth(1).as_deref() == Some("--empty") {
        println!("{}\n{}", server.url(), TEST_TOKEN);
        io::stdout().flush()?;
        io::stdin().read_line(&mut String::new())?;
        return Ok(());
    }
    if std::env::args().nth(1).as_deref() == Some("--pin-all-miss") {
        let tree = tmp.path().join("source");
        fs::create_dir(&tree)?;
        fs::write(tree.join("a.txt"), b"first")?;
        fs::write(tree.join("b.txt"), b"second")?;
        let (writer, _) = Writer::create(server.store(), "binding-test-only")?;
        let report = writer.import(
            &tree,
            &tmp.path().join("writer"),
            &ImportOptions::default(),
            |_| {},
        )?;
        if !report.is_success() || report.imported_files != 2 {
            return Err(format!("pin fixture import failed: {report:?}").into());
        }
        for id in server.store().blob_ids() {
            server.store().remove_blob(&id);
        }
        println!("{}\n{}", server.url(), TEST_TOKEN);
        io::stdout().flush()?;
        io::stdin().read_line(&mut String::new())?;
        return Ok(());
    }
    // Managed-store fixture: the §11 surface is enabled, nothing else is
    // prepopulated. Same two-line handshake as --empty.
    if std::env::args().nth(1).as_deref() == Some("--managed") {
        server.store().set_managed_enabled(true);
        println!("{}\n{}", server.url(), TEST_TOKEN);
        io::stdout().flush()?;
        io::stdin().read_line(&mut String::new())?;
        return Ok(());
    }
    // The storage-extension fixture is the prepopulated vault with the
    // checkpoint cache and the plan-only GC namespace enabled for the bearer.
    // `GcMode::Sweep` is display-only and never enabled here.
    if std::env::args().nth(1).as_deref() == Some("--storage") {
        server.store().set_storage_features(Some(StorageFeatures {
            checkpoint: true,
            max_checkpoint_bytes: Some(16 * 1024 * 1024),
            gc: Some(GcMode::Plan),
        }));
        // Optional checkpoint PUT refusal on the same fixture, for the typed
        // publication contract: `--storage 403:read_only` or `404:not_found`.
        match std::env::args().nth(2).as_deref() {
            None => {}
            Some("403:read_only") => server.refuse_checkpoint_put(Some((403, "read_only"))),
            Some("404:not_found") => server.refuse_checkpoint_put(Some((404, "not_found"))),
            Some(_) => return Err("unknown checkpoint refusal".into()),
        }
    }
    let tree = tmp.path().join("source");
    let album = tree.join("ภาพถ่าย/2025");
    fs::create_dir_all(&album)?;
    let photo = RgbImage::from_fn(96, 72, |x, y| Rgb([x as u8, y as u8, (x ^ y) as u8]));
    photo.save(album.join("ทะเล.jpg"))?;
    // Deliberately aperiodic across 4 MiB chunk boundaries. The JVM compares to this source file.
    let bytes: Vec<u8> = (0..(3 * 4 * 1024 * 1024 + 123usize))
        .map(|i| ((i % 251) ^ (i >> 17)) as u8)
        .collect();
    fs::write(album.join("many-chunks.bin"), bytes)?;
    fs::write(tree.join("cache-only.txt"), b"outside the pinned folder")?;

    let password = "binding-test-only";
    let (writer, _recovery) = Writer::create(server.store(), password)?;
    let report = writer.import(
        &tree,
        &tmp.path().join("writer"),
        &ImportOptions::default(),
        |_| {},
    )?;
    if !report.is_success() || report.imported_files != 3 {
        return Err(format!("fixture import failed: {report:?}").into());
    }
    println!(
        "{}\n{}\n{password}\n{}",
        server.url(),
        TEST_TOKEN,
        tree.display()
    );
    io::stdout().flush()?;
    // EOF from the test (also on JVM exit) releases the listener and removes all fixture files.
    io::stdin().read_line(&mut String::new())?;
    Ok(())
}
