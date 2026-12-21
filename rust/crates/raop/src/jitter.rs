//! Whole packets of sound between the clock of the capture and the clock of sending.

use crate::packets::SAMPLES_PER_PACKET;
use std::collections::VecDeque;

/// Starts, and starts again after running dry, only once `target` packets wait. Above `high` the
/// oldest are dropped back to `target`, which absorbs drift between the clocks and bursts.
pub struct JitterBuffer {
    queue: VecDeque<Box<[i16]>>,
    carry: Vec<i16>,
    priming: bool,
    /// Times it ran dry and silence went out instead.
    pub underruns: u64,
    /// Packets dropped because too many waited.
    pub dropped: u64,
    target: usize,
    high: usize,
}

impl JitterBuffer {
    /// Start level and high-water mark, in packets.
    pub fn new(target: usize, high: usize) -> Self {
        Self {
            queue: VecDeque::new(),
            carry: Vec::new(),
            priming: true,
            underruns: 0,
            dropped: 0,
            target,
            high: high.max(target.saturating_add(1)),
        }
    }

    /// Whole packets waiting.
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// Whether no whole packet waits.
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Takes interleaved stereo samples of any length; a rest waits for the next call.
    pub fn push(&mut self, pcm: &[i16]) {
        let mut pcm = pcm;
        let mut completed = None;
        if !self.carry.is_empty() {
            let missing = SAMPLES_PER_PACKET - self.carry.len();
            let take = missing.min(pcm.len());
            self.carry.extend_from_slice(&pcm[..take]);
            pcm = &pcm[take..];
            if self.carry.len() == SAMPLES_PER_PACKET {
                completed = Some(std::mem::take(&mut self.carry));
            }
        }
        let (packets, rest) = pcm.as_chunks::<SAMPLES_PER_PACKET>();
        self.carry.extend_from_slice(rest);
        let total = self.queue.len() + usize::from(completed.is_some()) + packets.len();
        let mut skip = 0;
        if total > self.high {
            let drop = total - self.target;
            let queued = drop.min(self.queue.len());
            self.queue.drain(..queued);
            skip = drop - queued;
            self.dropped += drop as u64;
        }
        let incoming = completed
            .as_deref()
            .into_iter()
            .chain(packets.iter().map(|p| &p[..]));
        self.queue.extend(incoming.skip(skip).map(Box::from));
    }

    /// The next packet, or `None` to send silence.
    pub fn read(&mut self) -> Option<Box<[i16]>> {
        if self.priming {
            if self.queue.len() < self.target {
                return None;
            }
            self.priming = false;
        }
        let packet = self.queue.pop_front();
        if packet.is_none() {
            self.underruns += 1;
            self.priming = true;
        }
        packet
    }

    /// Drops everything and primes again.
    pub fn clear(&mut self) {
        self.queue.clear();
        self.carry.clear();
        self.priming = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(value: i16) -> Vec<i16> {
        vec![value; SAMPLES_PER_PACKET]
    }

    #[test]
    fn jitter_buffer_primes_fills_with_silence_on_underrun_and_drops_on_overflow() {
        let mut j = JitterBuffer::new(3, 6);
        j.push(&packet(1));
        assert_eq!(j.read(), None);
        let mut two = packet(2);
        two.extend_from_slice(&packet(3)[..350]);
        j.push(&two);
        assert_eq!(j.read(), None, "still priming with 2 packets");
        j.push(&packet(3)[350..]);
        assert_eq!(j.read().expect("one")[0], 1);
        assert_eq!(j.read().expect("two")[0], 2);
        let third = j.read().expect("three");
        assert!(third.iter().all(|s| *s == 3), "the carry joined its packet");
        assert_eq!(j.read(), None);
        assert_eq!(j.underruns, 1);
        for i in 10..18 {
            j.push(&packet(i));
        }
        assert_eq!(j.dropped, 4);
        assert_eq!(j.read().expect("kept")[0], 14);
        j.clear();
        assert_eq!(j.len(), 0);
    }

    #[test]
    fn an_oversized_batch_does_not_allocate_packets_that_will_be_dropped() {
        let mut jitter = JitterBuffer::new(2, 4);
        jitter.push(&packet(1)[..2]);
        let mut batch = vec![2; 512 * SAMPLES_PER_PACKET - 2];
        batch.extend(packet(3));
        batch.extend(packet(4));
        batch.extend(&packet(5)[..2]);
        jitter.push(&batch);
        assert_eq!(jitter.dropped, 512);
        assert_eq!(jitter.queue.len(), 2);
        assert!(jitter.queue.capacity() <= 4);
        assert_eq!(jitter.read().unwrap().as_ref(), packet(3));
        assert_eq!(jitter.read().unwrap().as_ref(), packet(4));
        assert_eq!(jitter.carry, [5, 5]);
    }
}
