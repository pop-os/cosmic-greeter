// SPDX-License-Identifier: GPL-3.0-only

//! Runs the Face Unlock scanner next to the password prompt while locked.

use cosmic::iced::futures::channel::mpsc::Sender;
use cosmic::iced::futures::{SinkExt, future};
use cosmic::widget::image::Handle;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::Notify;

use crate::locker::Message;

/// Root-owned scanner. Exits with 0 only after a matching face.
const SCAN: &str = match option_env!("FACE_UNLOCK_TEST_SCAN") {
    Some(path) => path,
    None => "/usr/lib/face-unlock/scan",
};
const MAX_MESSAGE: usize = 4 * 1024 * 1024;

/// True at most twice a second, so mouse movement does not flood the app.
pub fn throttle() -> bool {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    now.abs_diff(LAST.load(Ordering::Relaxed)) >= 500 && {
        LAST.store(now, Ordering::Relaxed);
        true
    }
}

/// Resolves to true when the user was recognised. The scanner is killed on drop.
pub async fn scan(wake: Arc<Notify>, mut tx: Sender<cosmic::Action<Message>>) -> bool {
    let mut child = match Command::new(SCAN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            tracing::info!("face unlock not available: {}", err);
            return false;
        }
    };
    let (Some(mut stdin), Some(mut stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return false;
    };

    let reader = async {
        let mut head = [0u8; 5];
        while stdout.read_exact(&mut head).await.is_ok() {
            let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
            if len > MAX_MESSAGE {
                break;
            }
            let mut data = vec![0; len];
            if stdout.read_exact(&mut data).await.is_err() {
                break;
            }
            let message = match head[0] {
                b'F' => {
                    // Square RGBA picture
                    let side = (len / 4).isqrt();
                    if side == 0 || side * side * 4 != len {
                        break;
                    }
                    Message::FaceFrame(Handle::from_rgba(side as u32, side as u32, data))
                }
                b'T' => Message::FaceText(String::from_utf8_lossy(&data).into_owned()),
                _ => Message::FaceHide,
            };
            if tx.send(cosmic::Action::App(message)).await.is_err() {
                break;
            }
        }
    };
    let writer = async {
        loop {
            wake.notified().await;
            if stdin.write_all(b".").await.is_err() {
                future::pending::<()>().await;
            }
        }
    };
    tokio::select! {
        () = reader => {}
        () = writer => {}
    }

    let success = matches!(child.wait().await, Ok(status) if status.success());
    tracing::info!("face unlock finished, recognised: {}", success);
    success
}
