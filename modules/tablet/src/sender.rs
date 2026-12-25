//! Thread that sends pen samples to other PCs.
//!
//! The device loop must never wait for the daemon, so it only hands samples
//! over. While one message is being accepted, the next samples gather and go
//! out together.

use std::sync::mpsc::{Receiver, Sender, channel};

use crate::ipc::Notifier;
use crate::wire::{MAX_SAMPLES, Message, PenSample};

#[derive(Debug, Clone, PartialEq, Eq)]
struct Outgoing {
    pc: String,
    display: String,
    /// `None` announces the pen, so that the other PC can point the display out.
    sample: Option<PenSample>,
}

/// Hands samples to the sending thread. Never blocks.
#[derive(Clone)]
pub struct PenSender(Sender<Outgoing>);

impl PenSender {
    pub fn spawn(notifier: Notifier) -> Self {
        let (tx, rx) = channel();
        std::thread::Builder::new()
            .name("tablet-pen-sender".into())
            .spawn(move || run(&rx, |pc, message| notifier.send(pc, &message)))
            .expect("failed to spawn tablet pen sender");
        Self(tx)
    }

    pub fn send(&self, pc: &str, display: &str, sample: PenSample) {
        self.push(pc, display, Some(sample));
    }

    pub fn announce(&self, pc: &str, display: &str) {
        self.push(pc, display, None);
    }

    fn push(&self, pc: &str, display: &str, sample: Option<PenSample>) {
        let _ = self.0.send(Outgoing {
            pc: pc.to_string(),
            display: display.to_string(),
            sample,
        });
    }
}

fn run(rx: &Receiver<Outgoing>, mut deliver: impl FnMut(&str, Message)) {
    let mut next = rx.recv().ok();
    while let Some(first) = next.take() {
        let mut samples: Vec<PenSample> = first.sample.into_iter().collect();
        // Everything already waiting for the same display fits one message.
        while first.sample.is_some() && samples.len() < MAX_SAMPLES {
            match rx.try_recv() {
                Ok(more) if more.pc == first.pc && more.display == first.display => {
                    match more.sample {
                        Some(sample) => samples.push(sample),
                        None => {
                            next = Some(more);
                            break;
                        }
                    }
                }
                Ok(other) => {
                    next = Some(other);
                    break;
                }
                Err(_) => break,
            }
        }
        let message = Message::Pen {
            display: first.display,
            samples,
        };
        deliver(&first.pc, message);
        if next.is_none() {
            next = rx.recv().ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiting_samples_share_a_message_but_never_change_order_or_display() {
        let (tx, rx) = channel();
        let sender = PenSender(tx);
        let sample = |x| PenSample {
            x,
            ..PenSample::default()
        };
        sender.announce("a", "D1");
        for x in 0..3 {
            sender.send("a", "D1", sample(x << 8));
        }
        sender.send("a", "D2", sample(0));
        for x in 0..=MAX_SAMPLES as u32 {
            sender.send("b", "D1", sample(x << 8));
        }
        drop(sender);

        let mut sent = Vec::new();
        run(&rx, |pc, message| {
            assert!(message.encode().is_some());
            let Message::Pen { display, samples } = message else {
                panic!("not a pen message");
            };
            let xs: Vec<u32> = samples.iter().map(|s| s.x >> 8).collect();
            sent.push((pc.to_string(), display, xs));
        });
        let shape: Vec<_> = sent
            .iter()
            .map(|(pc, display, xs)| (pc.as_str(), display.as_str(), xs.len()))
            .collect();
        assert_eq!(
            shape,
            [
                ("a", "D1", 0),
                ("a", "D1", 3),
                ("a", "D2", 1),
                ("b", "D1", MAX_SAMPLES),
                ("b", "D1", 1),
            ]
        );
        assert_eq!(sent[1].2, [0, 1, 2]);
        assert_eq!(sent[4].2, [MAX_SAMPLES as u32]);
    }
}
