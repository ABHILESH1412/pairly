//! Browsing another device's files over the in-memory network: a PC shares a folder read-only,
//! with hidden files; the other side lists it and downloads a multi-piece file.
#![allow(clippy::unwrap_used)] // test helpers

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use pairly_core::memory::MemoryNetwork;
use pairly_core::{DeviceType, NodeConfig, NodeEvent, PairlyNode};
use pairly_plugins::files::{CHUNK, FileOp, FilesHost, FilesPlugin};

/// A PC sharing `root`, read-only, hidden files kept out.
struct Shared(PathBuf);

impl FilesHost for Shared {
    fn root(&self) -> Result<PathBuf, String> {
        Ok(self.0.clone())
    }
    fn allow_changes(&self) -> bool {
        false
    }
    fn show_hidden(&self) -> bool {
        false
    }
}

/// Shares nothing (the default).
struct Nothing;
impl FilesHost for Nothing {}

async fn start(
    net: &MemoryNetwork,
    addr: &str,
    host: Arc<dyn FilesHost>,
) -> (PairlyNode, Arc<FilesPlugin>) {
    let files = FilesPlugin::new(host);
    let node = PairlyNode::builder(NodeConfig::new(addr, DeviceType::Laptop))
        .transport(net.transport(addr))
        .plugin(files.clone())
        .start()
        .await
        .unwrap();
    (node, files)
}

async fn pair(a: &PairlyNode, b: &PairlyNode) {
    let (mut ae, mut be) = (a.subscribe(), b.subscribe());
    let (a_id, b_id) = (a.device_id(), b.device_id());
    while !a.devices().unwrap().iter().any(|d| d.id == b_id) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    a.request_pair(b_id).await.unwrap();
    for (rx, node, peer) in [(&mut ae, a, b_id), (&mut be, b, a_id)] {
        loop {
            if let NodeEvent::PairingRequested { .. } = rx.recv().await.unwrap() {
                node.confirm_pair(peer, true).unwrap();
                break;
            }
        }
    }
    for rx in [&mut ae, &mut be] {
        while !matches!(rx.recv().await.unwrap(), NodeEvent::Connected { .. }) {}
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn browse_and_download_a_shared_folder() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    std::fs::create_dir_all(root.join("Documents")).unwrap();
    std::fs::create_dir_all(root.join(".ssh")).unwrap();
    std::fs::write(root.join(".ssh/id"), "secret").unwrap();
    // Several pieces, the last one partial.
    let big: Vec<u8> = (0..(3 * CHUNK as usize + 12_345))
        .map(|i| (i % 251) as u8)
        .collect();
    std::fs::write(root.join("Documents/report.bin"), &big).unwrap();

    let net = MemoryNetwork::new();
    let (pc, pc_files) = start(&net, "pc", Arc::new(Shared(root.clone()))).await;
    let (phone, files) = start(&net, "phone", Arc::new(Nothing)).await;
    pair(&phone, &pc).await;
    let pc_id = pc.device_id();

    let top = files.list(pc_id, "").await.unwrap();
    let names: Vec<&str> = top.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["Documents"], "hidden folders aren't listed");
    let docs = files.list(pc_id, "Documents").await.unwrap();
    assert_eq!(
        (docs[0].name.as_str(), docs[0].size),
        ("report.bin", big.len() as u64)
    );

    let mut got = Vec::new();
    let mut last = 0;
    let size = files
        .download(
            pc_id,
            "Documents/report.bin",
            docs[0].size,
            |data| {
                got.extend_from_slice(data);
                Ok(())
            },
            |done| {
                assert!(done > last, "progress only grows");
                last = done;
            },
        )
        .await
        .unwrap();
    assert_eq!(size, big.len() as u64);
    assert!(got == big, "the download is byte-for-byte the file");

    // Read-only and no hidden files, whatever the asker tries.
    assert!(files.list(pc_id, ".ssh").await.is_err());
    assert!(files.read(pc_id, ".ssh/id", 0, 10).await.is_err());
    let delete = FileOp::Delete {
        path: "Documents/report.bin".into(),
    };
    assert!(files.ask(pc_id, delete).await.is_err());
    assert!(root.join("Documents/report.bin").exists());

    // A device that shares nothing says so.
    let err = pc_files
        .list(phone.device_id(), "")
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("doesn't share"), "{err}");

    pc.shutdown().await;
    phone.shutdown().await;
}

/// A phone sharing `root`, changes allowed.
struct Open(PathBuf);

impl FilesHost for Open {
    fn root(&self) -> Result<PathBuf, String> {
        Ok(self.0.clone())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn upload_files_of_any_size() {
    let dir = tempfile::tempdir().unwrap();
    let net = MemoryNetwork::new();
    let (phone, _) = start(&net, "phone", Arc::new(Open(dir.path().to_path_buf()))).await;
    let (pc, files) = start(&net, "pc", Arc::new(Nothing)).await;
    pair(&pc, &phone).await;

    let chunk = CHUNK as usize;
    // Largest first: the smaller ones then replace it and must leave nothing of it behind.
    for len in [9 * chunk + 777, 2 * chunk, chunk, 5, 0] {
        let data: Vec<u8> = (0..len).map(|i| (i % 249) as u8).collect();
        let source = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(source.path(), &data).unwrap();
        let file = Arc::new(std::fs::File::open(source.path()).unwrap());
        let mut last = 0;
        let sent = files
            .upload(phone.device_id(), file, len as u64, "up.bin", |done| {
                assert!(done >= last, "progress never goes back");
                last = done;
            })
            .await
            .unwrap();
        assert_eq!((sent, last), (len as u64, len as u64));
        let got = std::fs::read(dir.path().join("up.bin")).unwrap();
        assert!(got == data, "{len} bytes arrive as they were");
    }

    pc.shutdown().await;
    phone.shutdown().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn named_pipes_are_refused_not_waited_for() {
    let dir = tempfile::tempdir().unwrap();
    let pipe = dir.path().join("pipe");
    let made = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(made.unwrap().success());
    let net = MemoryNetwork::new();
    let (phone, _) = start(&net, "phone", Arc::new(Open(dir.path().to_path_buf()))).await;
    let (pc, files) = start(&net, "pc", Arc::new(Nothing)).await;
    pair(&pc, &phone).await;

    let write = FileOp::Write {
        path: "pipe".into(),
        offset: 0,
        data: b"x".to_vec(),
        create: true,
    };
    let quick = Duration::from_secs(5);
    let read = tokio::time::timeout(quick, files.read(phone.device_id(), "pipe", 0, 10)).await;
    assert!(read.expect("answered at once").is_err());
    let write = tokio::time::timeout(quick, files.ask(phone.device_id(), write)).await;
    assert!(write.expect("answered at once").is_err());

    pc.shutdown().await;
    phone.shutdown().await;
}
