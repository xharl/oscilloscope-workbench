//! AudioSink abstraction.
use owb_core::frame::Frame;

pub trait AudioSink {
    fn open(&mut self, fs: f64, channels: u16) -> Result<(), String>;
    fn write(&mut self, frame: &Frame) -> Result<(), String>;
    fn close(&mut self);
}

/// Discards frames after counting them — the headless stand-in for a device.
///
/// It accepts any sample rate / channel count (there is no device to disagree),
/// counts every accepted frame in `written`, and rejects writes while closed:
/// a closed drain is a caller bug, not something to swallow silently.
#[derive(Debug, Default)]
pub struct NullSink {
    pub written: u64,
    pub open: bool,
}

impl AudioSink for NullSink {
    fn open(&mut self, _fs: f64, _channels: u16) -> Result<(), String> {
        // Nothing to acquire: the frame rate and channel count are recorded by
        // the caller, not enforced here.
        self.open = true;
        Ok(())
    }

    fn write(&mut self, _frame: &Frame) -> Result<(), String> {
        if !self.open {
            return Err("NullSink: write before open".to_string());
        }
        self.written += 1;
        Ok(())
    }

    fn close(&mut self) {
        self.open = false;
    }
}

/// The default sink for headless builds: [`NullSink`]. The real device sink is
/// [`crate::cpal_sink::CpalSink`] / [`crate::cpal_sink::cpal_sink`].
pub fn default_sink() -> Box<dyn AudioSink> {
    Box::new(NullSink::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS: f64 = 48_000.0;

    fn frame() -> Frame {
        Frame::new(0, 4)
    }

    #[test]
    fn device_write_before_open_is_err() {
        let mut sink = NullSink::default();
        assert!(!sink.open, "a fresh sink is closed");
        let err = sink
            .write(&frame())
            .expect_err("write while closed must fail");
        assert!(!err.is_empty(), "the error explains itself: {err:?}");
        assert_eq!(sink.written, 0, "a rejected write must not count");
    }

    #[test]
    fn device_null_sink_open_write_close() {
        let mut sink = NullSink::default();
        assert!(sink.open(FS, 2).is_ok(), "open succeeds");
        assert!(sink.open, "open sets the flag");

        for expected in 1..=3u64 {
            assert!(sink.write(&frame()).is_ok(), "write {expected} succeeds");
            assert_eq!(sink.written, expected);
        }

        sink.close();
        assert!(!sink.open, "close clears the flag");
        assert_eq!(sink.written, 3, "closing keeps the count");

        // Reopening resumes counting where it stopped.
        assert!(sink.open(FS, 1).is_ok());
        assert!(sink.write(&frame()).is_ok());
        assert_eq!(sink.written, 4);
    }

    #[test]
    fn device_default_sink_is_a_live_null_sink() {
        let mut sink = default_sink();
        assert!(
            sink.write(&frame()).is_err(),
            "the default sink starts closed like any other"
        );
        sink.open(FS, 2).expect("open the default sink");
        sink.write(&frame()).expect("write once open");
        sink.close();
        assert!(sink.write(&frame()).is_err(), "closed sink rejects writes");
    }
}
