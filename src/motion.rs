//! Moves the cursor evenly while another PC controls it.
//!
//! Wi-Fi often holds movements back for 20 to 40 ms and then delivers them together. Followed as
//! they come, the cursor stands still and jumps. So once movements arrive in clumps, each stretch is
//! spread over the time the clumps are apart. On a steady network nothing is held back.

use crate::core::Point;
use std::time::{Duration, Instant};

/// How often to call `step` while `moving`.
pub const FRAME: Duration = Duration::from_millis(8);
/// The most the cursor may lag behind.
const MOST: Duration = Duration::from_millis(50);
/// Shorter waits than this do not show.
const LEAST: Duration = Duration::from_millis(12);
/// Movements closer than this were held back and delivered together.
const TOGETHER: Duration = Duration::from_millis(2);
/// After a longer silence the hand was resting.
const REST: Duration = Duration::from_millis(300);

#[derive(Default)]
pub struct Motion {
    at: (f64, f64),
    /// Where to be, and when.
    target: Option<(Point, Instant)>,
    stepped: Option<Instant>,
    heard: Option<Instant>,
    /// The wait before the latest clump.
    wait: Duration,
    /// How long to spread movements: the recent waits between clumps.
    spread: Duration,
}

impl Motion {
    pub fn moving(&self) -> bool {
        self.target.is_some()
    }

    /// A movement to `target` arrived. Returns where to put the cursor right now, if anywhere.
    pub fn aim(&mut self, now: Instant, cursor: Point, target: Point) -> Option<Point> {
        let gap = self.heard.replace(now).map_or(REST, |t| now.duration_since(t));
        if gap >= REST {
            self.wait = Duration::ZERO;
        } else if gap > TOGETHER {
            self.wait = gap;
            // Forgotten within a second or so once the network is steady again.
            self.spread = self.spread.saturating_sub(gap / 30);
        } else {
            self.spread = self.spread.max(self.wait.min(MOST));
        }
        if self.spread < LEAST {
            self.stop();
            return Some(target);
        }
        if self.target.is_none() {
            self.at = (cursor.0 as f64, cursor.1 as f64);
            self.stepped = Some(now);
        }
        self.target = Some((target, now + self.spread));
        None
    }

    /// The next position on the way.
    pub fn step(&mut self, now: Instant) -> Option<Point> {
        let (target, due) = self.target?;
        let from = self.stepped.replace(now)?;
        if now >= due {
            return self.land();
        }
        let part = (now - from).as_secs_f64() / (due - from).as_secs_f64();
        self.at.0 += (target.0 as f64 - self.at.0) * part;
        self.at.1 += (target.1 as f64 - self.at.1) * part;
        Some((self.at.0.round() as i32, self.at.1.round() as i32))
    }

    /// Goes the rest of the way at once, so that a click or key that follows happens there.
    pub fn land(&mut self) -> Option<Point> {
        self.target.take().map(|(target, _)| target)
    }

    /// Forgets the rest of the way.
    pub fn stop(&mut self) {
        self.target = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hand moving 5 pixels every 8 ms for 2 seconds, delivered with `delay`. Returns the distance
    /// the cursor covers in each 16 ms screen frame, and the furthest it is behind what arrived.
    fn play(delay: impl Fn(u64) -> u64, smooth: bool) -> (Vec<i32>, i32) {
        let start = Instant::now();
        let mut arrivals = Vec::new();
        for i in 0..250u64 {
            let at = (i * 8 + delay(i)).max(arrivals.last().map_or(0, |(t, _)| *t));
            arrivals.push((at, 5 * (i as i32 + 1)));
        }
        let (mut motion, mut cursor, mut heard, mut next) = (Motion::default(), 0, 0, 0);
        let (mut frames, mut shown, mut behind) = (Vec::new(), 0, 0);
        for ms in 0..2200 {
            let now = start + Duration::from_millis(ms);
            while next < arrivals.len() && arrivals[next].0 == ms {
                heard = arrivals[next].1;
                next += 1;
                let moved = if smooth { motion.aim(now, (cursor, 0), (heard, 0)) } else { Some((heard, 0)) };
                cursor = moved.map_or(cursor, |p| p.0);
            }
            if ms % 8 == 0 {
                cursor = motion.step(now).map_or(cursor, |p| p.0);
            }
            behind = behind.max(heard - cursor);
            if ms % 16 == 0 {
                frames.push(cursor - shown);
                shown = cursor;
            }
        }
        assert_eq!(cursor, 1250, "did not arrive");
        assert!(!motion.moving());
        (frames, behind)
    }

    /// Frames in the middle of the movement that stand still or jump, where 10 pixels are even.
    fn rough(frames: &[i32]) -> usize {
        frames[20..120].iter().filter(|d| **d < 4 || **d > 20).count()
    }

    #[test]
    fn clumped_movements_become_even() {
        let clumps = |i: u64| (40 - i * 8 % 40) % 40;
        // Delays that vary like those measured on a busy Wi-Fi: mostly 2 ms, often 20 to 35.
        let wifi = |i: u64| [2, 2, 3, 35, 28, 4, 2, 19, 2, 33, 25, 17, 9, 2, 2, 21, 5][(i % 17) as usize];
        for delay in [&clumps as &dyn Fn(u64) -> u64, &wifi] {
            let (raw, _) = play(delay, false);
            let (even, _) = play(delay, true);
            println!("rough frames of 100: {} before, {} after", rough(&raw), rough(&even));
            assert!(rough(&raw) >= 25, "{raw:?}");
            assert!(rough(&even) <= 2, "{even:?}");
        }
    }

    #[test]
    fn a_steady_network_adds_no_delay() {
        assert_eq!(play(|_| 3, true).1, 0);
        // Slow, careful movements are far apart, but not held back.
        let (mut motion, start) = (Motion::default(), Instant::now());
        for i in 0..50 {
            let now = start + Duration::from_millis(i as u64 * 35);
            assert_eq!(motion.aim(now, (i, 0), (i + 1, 0)), Some((i + 1, 0)));
        }
    }

    #[test]
    fn a_click_happens_at_the_target() {
        let (mut motion, start) = (Motion::default(), Instant::now());
        let at = |ms| start + Duration::from_millis(ms);
        motion.aim(at(0), (0, 0), (5, 0));
        motion.aim(at(40), (5, 0), (10, 0));
        assert_eq!(motion.aim(at(40), (10, 0), (90, 0)), None);
        assert!(motion.step(at(50)).unwrap().0 < 40);
        assert_eq!(motion.land(), Some((90, 0)));
        assert_eq!((motion.step(at(60)), motion.land()), (None, None));
    }
}
