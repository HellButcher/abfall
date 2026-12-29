//! Tri-color marking state combined with the root count
//!
//! Every GC object has a single atomic state word:
//!
//! ```text
//!  usize::BITS-1           2   1   0
//! +-------------------------+---+---+
//! |       root count        | color |
//! +-------------------------+---+---+
//! ```
//!
//! Colors of the tri-color marking algorithm:
//! - White (`00`): not (yet) reached in the current cycle, candidate for collection
//! - Gray (`01`): reachable, queued for scanning
//! - Black (`11`): reachable and scanned
//!
//! Each transition is a single `fetch_or`/`fetch_and` that preserves the root
//! count. An object with a root count > 0 is never collected, so it is only
//! collectable when the whole word is `0` (white and unrooted).

use std::sync::atomic::{AtomicUsize, Ordering};

const COLOR_MASK: usize = 0b11;
const GRAY: usize = 0b01;
const BLACK: usize = 0b11;
const ROOT_ONE: usize = 0b100;
const ROOT_SHIFT: u32 = 2;

/// The color of an object in the tri-color marking algorithm
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    /// Potentially unreachable, candidate for collection
    White,
    /// Reachable but not yet scanned
    Gray,
    /// Reachable and fully scanned
    Black,
}

/// Atomic combined color and root-count state of a GC object
pub struct GcState(AtomicUsize);

impl GcState {
    /// White with a root count of 1 (newly allocated objects are rooted)
    #[inline]
    pub const fn new_rooted() -> Self {
        Self(AtomicUsize::new(ROOT_ONE))
    }

    #[cfg(test)]
    pub fn color(&self) -> Color {
        match self.0.load(Ordering::Acquire) & COLOR_MASK {
            0 => Color::White,
            GRAY => Color::Gray,
            BLACK => Color::Black,
            _ => unreachable!("invalid GC color"),
        }
    }

    /// Transition White -> Gray. Returns `true` if this call made the transition.
    #[inline]
    pub fn mark_white_to_gray(&self) -> bool {
        self.0.fetch_or(GRAY, Ordering::AcqRel) & COLOR_MASK == 0
    }

    #[inline]
    pub fn mark_black(&self) {
        self.0.fetch_or(BLACK, Ordering::AcqRel);
    }

    #[inline]
    pub fn reset_white(&self) {
        self.0.fetch_and(!COLOR_MASK, Ordering::Release);
    }

    /// Increments the root count; returns the previous root count.
    ///
    /// `SeqCst` pairs with the `SeqCst` phase accesses of the heap: either the
    /// root scan observes the root, or the mutator observes the marking phase.
    #[inline]
    pub fn inc_root(&self) -> usize {
        self.0.fetch_add(ROOT_ONE, Ordering::SeqCst) >> ROOT_SHIFT
    }

    /// Decrements the root count; returns the previous root count.
    ///
    /// Releases all prior accesses through the root to the sweeper, which
    /// observes the state with `Acquire` before freeing the object.
    #[inline]
    pub fn dec_root(&self) -> usize {
        self.0.fetch_sub(ROOT_ONE, Ordering::SeqCst) >> ROOT_SHIFT
    }

    #[inline]
    pub fn is_root(&self) -> bool {
        self.0.load(Ordering::SeqCst) >= ROOT_ONE
    }

    /// White and not rooted: the object can be collected after marking.
    #[inline]
    pub fn is_white_unrooted(&self) -> bool {
        self.0.load(Ordering::Acquire) == 0
    }

    #[inline]
    pub fn is_white(&self) -> bool {
        self.0.load(Ordering::Acquire) & COLOR_MASK == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_transitions_preserve_root_count() {
        let s = GcState::new_rooted();
        assert!(s.is_white() && s.is_root() && !s.is_white_unrooted());
        assert!(s.mark_white_to_gray());
        assert!(!s.mark_white_to_gray());
        assert_eq!(s.color(), Color::Gray);
        s.mark_black();
        assert_eq!(s.color(), Color::Black);
        assert!(!s.mark_white_to_gray(), "black must stay black");
        assert_eq!(s.color(), Color::Black);
        assert_eq!(s.inc_root(), 1);
        assert_eq!(s.dec_root(), 2);
        assert_eq!(s.dec_root(), 1);
        assert!(!s.is_root() && !s.is_white_unrooted());
        s.reset_white();
        assert!(s.is_white_unrooted());
    }
}
