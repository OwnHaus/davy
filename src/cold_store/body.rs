//! The body of an upload, read from its file in pieces so a large cold
//! file never sits in memory whole.

use axum::body::Bytes;
use http_body_util::Channel;
use std::{io, path::PathBuf};
use tokio::io::AsyncReadExt as _;

const PIECE: usize = 256 << 10;

/// `size` bytes of the file at `path` as a body. A file of another length,
/// or one that fails to read, ends the body with an error, so the upload
/// fails rather than sending other bytes. Call it inside a runtime.
pub fn file(path: PathBuf, size: u64) -> reqwest::Body {
    let (mut tx, body) = Channel::<Bytes, io::Error>::new(2);
    tokio::spawn(async move {
        let mut sent = 0u64;
        let read = async {
            let mut file = tokio::fs::File::open(&path).await?;
            loop {
                let mut piece = vec![0; PIECE];
                let n = file.read(&mut piece).await?;
                if n == 0 {
                    break;
                }
                sent += n as u64;
                if sent > size {
                    break;
                }
                piece.truncate(n);
                if tx.send_data(Bytes::from(piece)).await.is_err() {
                    // The request ended; nobody reads the rest.
                    return Ok(());
                }
            }
            if sent == size {
                Ok(())
            } else {
                Err(io::Error::other(
                    "the file changed length while it was sent",
                ))
            }
        };
        if let Err(e) = read.await {
            tx.abort(e);
        }
    });
    reqwest::Body::wrap(body)
}
