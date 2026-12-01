use crate::{
    protocol::{Frame, MAX_FRAME_BYTES, read_frame},
    workspace,
};
use std::{fs, os::unix::fs::symlink};
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn protocol_rejects_unknown_fields_and_bounds_input_before_dispatch() {
    for raw in [
        r#"{"kind":"start","mode":"stdio","command":["cat"]}"#,
        r#"{"Kind":"start","mode":"stdio","command":["cat"],"environment":null}"#,
    ] {
        Frame::decode(raw.as_bytes())
            .unwrap()
            .validate_start()
            .unwrap();
    }
    for raw in [
        r#"{"kind":"start","mode":"stdio","command":["cat"],"extra":true}"#,
        r#"{"kind":"start","mode":"stdio","command":["cat"]} {}"#,
    ] {
        assert!(Frame::decode(raw.as_bytes()).is_err());
    }
    for raw in [
        r#"{"kind":"start","mode":"other","command":["cat"]}"#,
        r#"{"kind":"start","mode":"stdio","command":["cat"],"environment":{"BAD-NAME":"x"}}"#,
        r#"{"kind":"start","mode":"stdio","command":["cat","\u0000"]}"#,
    ] {
        assert!(
            Frame::decode(raw.as_bytes())
                .unwrap()
                .validate_start()
                .is_err()
        );
    }
    assert_eq!(
        Frame::decode(br#"{"kind":"stdin","data":"AP8="}"#)
            .unwrap()
            .bytes(),
        [0, 255]
    );
    assert_eq!(
        Frame::decode(br#"{"kind":"stdin","data":"Zh=="}"#)
            .unwrap()
            .bytes(),
        b"f"
    );
    assert_eq!(
        Frame::decode(br#"{"kind":"stdin","data":[null,255]}"#)
            .unwrap()
            .bytes(),
        [0, 255]
    );
    assert_eq!(
        Frame::decode(br#"{"kind":"stdout","id":"\ud800"}"#)
            .unwrap()
            .id,
        "�"
    );
    let mut oversized = std::io::Cursor::new(vec![b' '; MAX_FRAME_BYTES + 2]);
    assert!(read_frame(&mut oversized).await.is_err());
    let mut line = std::io::Cursor::new(b"{\"kind\":\"stdin-close\"}\r\n");
    assert_eq!(read_frame(&mut line).await.unwrap().kind, "stdin-close");
    assert!(crate::serve().await.is_err());
}

#[test]
fn workspace_round_trip_preserves_bytes_and_rejects_links() {
    let root = fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(format!("elysian-workspace-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    let source = root.join("source");
    let target = root.join("target");
    fs::create_dir_all(source.join("nested")).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(source.join("nested/input"), b"\0\xffhello").unwrap();
    let stop = CancellationToken::new();
    workspace::copy_initial(&source, &target, &stop).unwrap();
    let mut bytes = Vec::new();
    workspace::archive(&target, &mut bytes, &stop).unwrap();
    let mut tar = tar::Archive::new(&bytes[..]);
    let mut entries = tar.entries().unwrap();
    let mut entry = entries.next().unwrap().unwrap();
    assert_eq!(entry.path().unwrap(), std::path::Path::new("nested/input"));
    assert_eq!(entry.header().mode().unwrap(), 0o600);
    let mut content = Vec::new();
    std::io::Read::read_to_end(&mut entry, &mut content).unwrap();
    assert_eq!(content, b"\0\xffhello");
    assert!(entries.next().is_none());
    // Inject cancellation or truncation after the TAR header has committed the file size.
    struct FaultWriter {
        file: fs::File,
        stop: CancellationToken,
        cancel: bool,
    }
    impl std::io::Write for FaultWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.cancel {
                self.stop.cancel();
            } else {
                self.file.set_len(0)?;
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    for cancel in [true, false] {
        let token = CancellationToken::new();
        let writer = FaultWriter {
            file: fs::OpenOptions::new()
                .write(true)
                .open(target.join("nested/input"))
                .unwrap(),
            stop: token.clone(),
            cancel,
        };
        assert!(workspace::archive(&target, writer, &token).is_err());
    }
    symlink("nested/input", target.join("link")).unwrap();
    assert!(workspace::archive(&target, Vec::new(), &stop).is_err());
    fs::remove_file(target.join("link")).unwrap();
    fs::hard_link(target.join("nested/input"), target.join("hardlink")).unwrap();
    assert!(workspace::archive(&target, Vec::new(), &stop).is_err());
}
