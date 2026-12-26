//! A cursor may arrive from either the capture thread or a relative input event.
//! Both use one per-viewer record of which images are already on the control stream.

use rd_protocol::{encode_control_message_bytes, CursorShape, PluginControlMessage};
use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

const MAX_MESSAGE: usize = 48 * 1024;

#[derive(Debug)]
pub struct CursorImage {
    id: u64,
    message: PluginControlMessage,
}

impl CursorImage {
    /// A rejected high-resolution image can still be retried at point resolution.
    pub fn from_png(width: u8, height: u8, hot_x: u8, hot_y: u8, png: &[u8]) -> Option<Arc<Self>> {
        if !(1..=128).contains(&width)
            || !(1..=128).contains(&height)
            || hot_x >= width
            || hot_y >= height
            || png.len() > MAX_MESSAGE / 4 * 3
            || !png.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")
        {
            return None;
        }
        let w = u32::from_be_bytes(png.get(16..20)?.try_into().ok()?);
        let h = u32::from_be_bytes(png.get(20..24)?.try_into().ok()?);
        if ![1, 2]
            .iter()
            .any(|scale| w == u32::from(width) * scale && h == u32::from(height) * scale)
        {
            return None;
        }
        let mut hash = DefaultHasher::new();
        (width, height, hot_x, hot_y, png).hash(&mut hash);
        let id = hash.finish();
        let message = PluginControlMessage::CursorImage {
            id: format!("{id:016x}"),
            width,
            height,
            hot_x,
            hot_y,
            png: base64(png),
        };
        if encode_control_message_bytes(&message).ok()?.len() > MAX_MESSAGE {
            return None;
        }
        Some(Arc::new(Self { id, message }))
    }
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let bits = u32::from_be_bytes([
            0,
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ]);
        for (index, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            out.push(if index > chunk.len() {
                '='
            } else {
                TABLE[((bits >> shift) & 63) as usize] as char
            });
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct CursorState {
    pub x: f64,
    pub y: f64,
    pub visible: bool,
    pub shape: CursorShape,
    pub image: Option<Arc<CursorImage>>,
}

pub type CursorKey = (i32, i32, bool, CursorShape, Option<u64>);

impl CursorState {
    pub fn key(&self) -> CursorKey {
        (
            (self.x * 10_000.0).round() as i32,
            (self.y * 10_000.0).round() as i32,
            self.visible,
            self.shape,
            self.image.as_ref().map(|i| i.id),
        )
    }
}

#[derive(Clone)]
pub struct CursorSender {
    tx: mpsc::Sender<PluginControlMessage>,
    sent: Option<Arc<Mutex<HashSet<u64>>>>,
}

impl CursorSender {
    pub fn new(tx: mpsc::Sender<PluginControlMessage>, enabled: bool) -> Self {
        Self {
            tx,
            sent: enabled.then(Default::default),
        }
    }

    pub fn send(&self, cursor: CursorState) {
        let state = |image| PluginControlMessage::CursorState {
            x: cursor.x,
            y: cursor.y,
            visible: cursor.visible,
            shape: cursor.shape,
            image,
        };
        if let (Some(sent), Some(image)) = (&self.sent, cursor.image) {
            let mut sent = sent.lock().unwrap_or_else(|e| e.into_inner());
            let first = !sent.contains(&image.id);
            // Reserve both slots before publishing an ID, even if the control stream is congested.
            let Ok(mut slots) = self.tx.try_reserve_many(if first { 2 } else { 1 }) else {
                return;
            };
            if first {
                slots.next().unwrap().send(image.message.clone());
                sent.insert(image.id);
            }
            slots
                .next()
                .unwrap()
                .send(state(Some(format!("{:016x}", image.id))));
        } else {
            let _ = self.tx.try_send(state(None));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rd_protocol::encode_control_message;

    fn image(hot_x: u8, size: usize) -> Option<Arc<CursorImage>> {
        let mut png = vec![0; size];
        png[..16].copy_from_slice(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR");
        png[19] = 16;
        png[23] = 24;
        CursorImage::from_png(8, 12, hot_x, 5, &png)
    }

    fn sample(hot_x: u8) -> CursorState {
        CursorState {
            x: 0.25,
            y: 0.5,
            visible: true,
            shape: CursorShape::PointingHand,
            image: image(hot_x, 64),
        }
    }

    #[test]
    fn base64_encodes_padding_and_binary_data() {
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(&[255, 254, 253, 0]), "//79AA==");
    }

    #[test]
    fn checks_geometry_scale_and_size_including_json_and_framing() {
        assert!(image(8, 64).is_none());
        assert!(image(1, 36 * 1024).is_none());
        let accepted = image(1, 36 * 1024 - 96).unwrap();
        assert!(encode_control_message(&accepted.message).unwrap().len() <= 48 * 1024);
        assert!(CursorImage::from_png(0, 1, 0, 0, &[]).is_none());
        let mut png = *b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x81\0\0\0\x10";
        assert!(CursorImage::from_png(129, 16, 0, 0, &png).is_none());
        png[19] = 16;
        assert!(CursorImage::from_png(16, 16, 0, 0, &png).is_some());
        assert!(CursorImage::from_png(16, 8, 0, 0, &png).is_none());
        assert!(CursorImage::from_png(8, 8, 0, 8, &png).is_none());
        assert_ne!(image(1, 64).unwrap().id, image(1, 65).unwrap().id);
    }

    #[test]
    fn first_use_sends_image_before_state_once_per_viewer() {
        for _ in 0..2 {
            let (tx, mut rx) = mpsc::channel(16);
            let sender = CursorSender::new(tx, true);
            let input = sender.clone();
            sender.send(sample(1));
            let first = match rx.try_recv().unwrap() {
                PluginControlMessage::CursorImage { id, .. } => id,
                _ => panic!("expected image before reference"),
            };
            assert_eq!(first.len(), 16);
            assert!(first
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
            let check_state = |msg| match msg {
                PluginControlMessage::CursorState {
                    image,
                    shape: CursorShape::PointingHand,
                    ..
                } => image,
                _ => panic!("expected cursor state"),
            };
            assert_eq!(check_state(rx.try_recv().unwrap()), Some(first.clone()));
            input.send(CursorState {
                x: 0.75,
                ..sample(1)
            });
            assert_eq!(check_state(rx.try_recv().unwrap()), Some(first.clone()));
            sender.send(sample(2));
            assert!(
                matches!(rx.try_recv(), Ok(PluginControlMessage::CursorImage { id, .. }) if id != first)
            );
            assert_ne!(check_state(rx.try_recv().unwrap()), Some(first.clone()));
            input.send(sample(1));
            assert_eq!(check_state(rx.try_recv().unwrap()), Some(first));
            sender.send(CursorState {
                image: None,
                ..sample(1)
            });
            assert_eq!(check_state(rx.try_recv().unwrap()), None);
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn no_image_or_reference_without_opt_in() {
        let (tx, mut rx) = mpsc::channel(8);
        CursorSender::new(tx, false).send(sample(2));
        let wire = serde_json::to_value(rx.try_recv().unwrap()).unwrap();
        assert_eq!(wire["type"], "cursor.state");
        assert_eq!(wire["shape"], "pointingHand");
        assert!(wire.get("image").is_none());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_full_channel_never_marks_a_dropped_image_as_sent() {
        let (tx, mut rx) = mpsc::channel(2);
        let sender = CursorSender::new(tx, true);
        sender.send(CursorState {
            image: None,
            ..sample(1)
        });
        sender.send(sample(1));
        rx.try_recv().unwrap();
        sender.send(sample(1));
        assert!(matches!(
            rx.try_recv(),
            Ok(PluginControlMessage::CursorImage { .. })
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(PluginControlMessage::CursorState { image: Some(_), .. })
        ));
    }
}
