// Copyright 2026 System76 <info@system76.com>
// SPDX-License-Identifier: GPL-3.0-only

use cosmic::iced::futures::{SinkExt, StreamExt, channel::mpsc};
use std::time::Duration;
use tokio::sync::watch;
use zbus::{Connection, OwnedObjectPath, proxy};

const RETRY_DELAY: Duration = Duration::from_secs(1);

#[proxy(
    interface = "net.reactivated.Fprint.Manager",
    default_service = "net.reactivated.Fprint",
    default_path = "/net/reactivated/Fprint/Manager"
)]
trait FprintManager {
    fn get_default_device(&self) -> zbus::Result<OwnedObjectPath>;
}

#[proxy(
    interface = "net.reactivated.Fprint.Device",
    default_service = "net.reactivated.Fprint"
)]
trait FprintDevice {
    fn list_enrolled_fingers(&self, username: &str) -> zbus::Result<Vec<String>>;
    fn claim(&self, username: &str) -> zbus::Result<()>;
    fn release(&self) -> zbus::Result<()>;
    fn verify_start(&self, finger_name: &str) -> zbus::Result<()>;
    fn verify_stop(&self) -> zbus::Result<()>;

    #[zbus(signal)]
    fn verify_status(&self, result: String, done: bool) -> zbus::Result<()>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FingerprintEvent {
    Unavailable,
    Ready,
    Matched,
    NoMatch { remaining: u32 },
    Retry,
    LockedOut,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VerifyOutcome {
    Matched,
    NoMatch { remaining: u32 },
    Retry,
    LockedOut,
    Disconnected,
    UnknownError,
}

/// Tracks failed fingerprint verification attempts without consuming tries on
/// recoverable scan errors (e.g. off-center or brief touch).
#[derive(Clone, Debug)]
pub struct FingerprintTracker {
    failed_attempts: u32,
    max_tries: u32,
}

impl FingerprintTracker {
    pub const fn new(max_tries: u32) -> Self {
        Self {
            failed_attempts: 0,
            max_tries,
        }
    }

    pub const fn is_locked_out(&self) -> bool {
        self.failed_attempts >= self.max_tries
    }

    pub fn record_status(&mut self, result: &str) -> VerifyOutcome {
        match result {
            "verify-match" => VerifyOutcome::Matched,
            "verify-no-match" => {
                self.failed_attempts = self.failed_attempts.saturating_add(1);
                if self.failed_attempts >= self.max_tries {
                    VerifyOutcome::LockedOut
                } else {
                    VerifyOutcome::NoMatch {
                        remaining: self.max_tries - self.failed_attempts,
                    }
                }
            }
            "verify-retry-scan"
            | "verify-swipe-too-short"
            | "verify-finger-not-centered"
            | "verify-remove-and-retry" => VerifyOutcome::Retry,
            "verify-disconnected" => VerifyOutcome::Disconnected,
            _ => VerifyOutcome::UnknownError,
        }
    }
}

async fn send_event(tx: &mut mpsc::Sender<FingerprintEvent>, event: FingerprintEvent) {
    if let Err(err) = tx.send(event).await {
        tracing::debug!("failed to send fingerprint event: {}", err);
    }
}

async fn sleep_or_cancel(duration: Duration, cancel: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(duration) => false,
        _ = cancel.changed() => *cancel.borrow(),
    }
}

/// Runs fingerprint verification indefinitely (no timeout) in parallel with
/// password authentication until cancelled, matched, or `max_tries` failed
/// matches occur.
pub async fn run_fingerprint_verify(
    username: String,
    max_tries: u32,
    mut cancel: watch::Receiver<bool>,
    mut tx: mpsc::Sender<FingerprintEvent>,
) {
    if max_tries == 0 {
        send_event(&mut tx, FingerprintEvent::Unavailable).await;
        return;
    }

    let connection = match Connection::system().await {
        Ok(conn) => conn,
        Err(err) => {
            tracing::debug!("fprintd: system bus unavailable: {}", err);
            send_event(&mut tx, FingerprintEvent::Unavailable).await;
            return;
        }
    };

    let manager = match FprintManagerProxy::new(&connection).await {
        Ok(mgr) => mgr,
        Err(err) => {
            tracing::debug!("fprintd: failed to create manager proxy: {}", err);
            send_event(&mut tx, FingerprintEvent::Unavailable).await;
            return;
        }
    };

    let device_path = match manager.get_default_device().await {
        Ok(path) => path,
        Err(err) => {
            tracing::debug!("fprintd: no default fingerprint device: {}", err);
            send_event(&mut tx, FingerprintEvent::Unavailable).await;
            return;
        }
    };

    let device = match FprintDeviceProxy::builder(&connection)
        .path(&device_path)
        .build()
        .await
    {
        Ok(dev) => dev,
        Err(err) => {
            tracing::debug!("fprintd: failed to create device proxy: {}", err);
            send_event(&mut tx, FingerprintEvent::Unavailable).await;
            return;
        }
    };

    match device.list_enrolled_fingers(&username).await {
        Ok(fingers) if !fingers.is_empty() => {}
        Ok(_) => {
            tracing::debug!("fprintd: no enrolled fingers for {}", username);
            send_event(&mut tx, FingerprintEvent::Unavailable).await;
            return;
        }
        Err(err) => {
            tracing::debug!("fprintd: failed to list enrolled fingers: {}", err);
            send_event(&mut tx, FingerprintEvent::Unavailable).await;
            return;
        }
    }

    let mut tracker = FingerprintTracker::new(max_tries);
    let mut first_ready = true;

    while !*cancel.borrow() && !tracker.is_locked_out() {
        if let Err(err) = device.claim(&username).await {
            tracing::debug!("fprintd: claim failed: {}", err);
            if sleep_or_cancel(RETRY_DELAY, &mut cancel).await {
                break;
            }
            continue;
        }

        let mut signals = match device.receive_verify_status().await {
            Ok(stream) => stream,
            Err(err) => {
                tracing::debug!("fprintd: failed to subscribe to VerifyStatus: {}", err);
                let _ = device.release().await;
                if sleep_or_cancel(RETRY_DELAY, &mut cancel).await {
                    break;
                }
                continue;
            }
        };

        if let Err(err) = device.verify_start("any").await {
            tracing::debug!("fprintd: VerifyStart failed: {}", err);
            let _ = device.release().await;
            if sleep_or_cancel(RETRY_DELAY, &mut cancel).await {
                break;
            }
            continue;
        }

        if first_ready {
            first_ready = false;
            send_event(&mut tx, FingerprintEvent::Ready).await;
        }

        let mut should_reconnect = false;
        let mut finished = false;

        loop {
            tokio::select! {
                changed = cancel.changed() => {
                    if changed.is_err() || *cancel.borrow() {
                        finished = true;
                        break;
                    }
                }
                signal = signals.next() => {
                    let Some(signal) = signal else {
                        should_reconnect = true;
                        break;
                    };
                    let Ok(args) = signal.args() else {
                        continue;
                    };
                    let outcome = tracker.record_status(&args.result);
                    match outcome {
                        VerifyOutcome::Matched => {
                            let _ = device.verify_stop().await;
                            let _ = device.release().await;
                            send_event(&mut tx, FingerprintEvent::Matched).await;
                            return;
                        }
                        VerifyOutcome::NoMatch { remaining } => {
                            send_event(&mut tx, FingerprintEvent::NoMatch { remaining }).await;
                            if args.done {
                                let _ = device.verify_stop().await;
                                if let Err(err) = device.verify_start("any").await {
                                    tracing::debug!("fprintd: restart VerifyStart failed: {}", err);
                                    should_reconnect = true;
                                    break;
                                }
                            }
                        }
                        VerifyOutcome::Retry => {
                            send_event(&mut tx, FingerprintEvent::Retry).await;
                            if args.done {
                                let _ = device.verify_stop().await;
                                if let Err(err) = device.verify_start("any").await {
                                    tracing::debug!("fprintd: restart VerifyStart failed: {}", err);
                                    should_reconnect = true;
                                    break;
                                }
                            }
                        }
                        VerifyOutcome::LockedOut => {
                            let _ = device.verify_stop().await;
                            let _ = device.release().await;
                            send_event(&mut tx, FingerprintEvent::LockedOut).await;
                            return;
                        }
                        VerifyOutcome::Disconnected | VerifyOutcome::UnknownError => {
                            should_reconnect = true;
                            break;
                        }
                    }
                }
            }
        }

        let _ = device.verify_stop().await;
        let _ = device.release().await;

        if finished {
            break;
        }
        if should_reconnect && sleep_or_cancel(RETRY_DELAY, &mut cancel).await {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_no_matches_lock_out() {
        let mut tracker = FingerprintTracker::new(3);
        assert_eq!(
            tracker.record_status("verify-no-match"),
            VerifyOutcome::NoMatch { remaining: 2 }
        );
        assert!(!tracker.is_locked_out());
        assert_eq!(
            tracker.record_status("verify-no-match"),
            VerifyOutcome::NoMatch { remaining: 1 }
        );
        assert!(!tracker.is_locked_out());
        assert_eq!(
            tracker.record_status("verify-no-match"),
            VerifyOutcome::LockedOut
        );
        assert!(tracker.is_locked_out());
    }

    #[test]
    fn retry_errors_do_not_consume_tries() {
        let mut tracker = FingerprintTracker::new(3);
        assert_eq!(
            tracker.record_status("verify-retry-scan"),
            VerifyOutcome::Retry
        );
        assert_eq!(
            tracker.record_status("verify-finger-not-centered"),
            VerifyOutcome::Retry
        );
        assert_eq!(
            tracker.record_status("verify-swipe-too-short"),
            VerifyOutcome::Retry
        );
        assert_eq!(
            tracker.record_status("verify-remove-and-retry"),
            VerifyOutcome::Retry
        );
        assert_eq!(
            tracker.record_status("verify-no-match"),
            VerifyOutcome::NoMatch { remaining: 2 }
        );
    }

    #[test]
    fn match_succeeds_on_any_try() {
        let mut t1 = FingerprintTracker::new(3);
        assert_eq!(t1.record_status("verify-match"), VerifyOutcome::Matched);

        let mut t2 = FingerprintTracker::new(3);
        assert_eq!(
            t2.record_status("verify-no-match"),
            VerifyOutcome::NoMatch { remaining: 2 }
        );
        assert_eq!(t2.record_status("verify-match"), VerifyOutcome::Matched);

        let mut t3 = FingerprintTracker::new(3);
        assert_eq!(
            t3.record_status("verify-no-match"),
            VerifyOutcome::NoMatch { remaining: 2 }
        );
        assert_eq!(
            t3.record_status("verify-no-match"),
            VerifyOutcome::NoMatch { remaining: 1 }
        );
        assert_eq!(t3.record_status("verify-match"), VerifyOutcome::Matched);
    }
}
