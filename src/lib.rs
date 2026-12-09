//! Rust binding for [opal](https://github.com/RealBitdancer/opal), the OPL3
//! (Yamaha YMF262) and OPL2 FM synthesis emulator.
//!
//! Copyright (c) 2026 Bitdancer (github.com/RealBitdancer).
//! SPDX-License-Identifier: MIT
//!
//! The structs below mirror `include/opal/opal.h` field for field. The test
//! suite verifies every size and offset against the C compiler, so a layout
//! change upstream fails the build loudly instead of corrupting state.
//!
//! # Quick start
//!
//! ```
//! use opal::Opal;
//!
//! let mut chip = Opal::new(44_100);
//! chip.write_reg(0x105, 0x01); // OPL3 mode
//!
//! let mut frames = [0i16; 256];
//! chip.render(&mut frames);
//! ```
//!
//! Prefer [`Opal::boxed`] when the ~18 KiB chip state should stay off the stack.
//!
//! While NEW (register 105h bit 0) is clear, writes to the second register array
//! land in the first (except 105h itself), E0h writes keep only waveforms 0-3,
//! and a C0h write turns on both speakers. Changing NEW leaves earlier writes as
//! they are, except the last operator or channel register. Any write below 20h
//! stores that register again, so a 105h write applies its waveform or speaker
//! bits under the new mode. All 18 channels keep playing, and four-operator
//! pairs follow register 104h alone.
//!
//! [`Opal`] derefs to the raw mirror [`ffi::Opal`], so chip state such as
//! `chip.op[3].eg_out` reads directly. Safe code cannot write it. The C core
//! uses several fields unchecked as array indices and shift counts, so a bad
//! value would be undefined behavior. [`Opal::raw_mut`] gives write access
//! under an `unsafe` contract.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

use alloc::boxed::Box;
use core::ffi::c_int;
use core::fmt;
use core::mem::MaybeUninit;
use core::ops::Deref;

/// Bound opal major version (`OPAL_VERSION_MAJOR`).
pub const VERSION_MAJOR: u32 = 4;
/// Bound opal minor version (`OPAL_VERSION_MINOR`).
pub const VERSION_MINOR: u32 = 0;
/// Bound opal patch version (`OPAL_VERSION_PATCH`).
pub const VERSION_PATCH: u32 = 0;
/// Packed opal version: `major * 10000 + minor * 100 + patch` (`OPAL_VERSION`).
pub const VERSION: u32 = VERSION_MAJOR * 10_000 + VERSION_MINOR * 100 + VERSION_PATCH;

/// Native OPL3 sample rate in hertz.
pub const OPL3_SAMPLE_RATE: u32 = 49_716;
/// Number of melodic/rhythm channels in an OPL3 instance.
pub const CHANNEL_COUNT: usize = 18;
/// Number of channels in each of the two register arrays.
pub const CHANNELS_PER_BANK: usize = 9;
/// Number of operators (slots) in an OPL3 instance.
pub const OPERATOR_COUNT: usize = 36;
/// Operator outputs kept per row of [`ffi::Opal::feedback_history`].
pub const FEEDBACK_DEPTH: usize = 4;
/// Size of the buffered register-write queue. It holds at most
/// `WRITE_BUF_SIZE - 1` pending writes.
pub const WRITE_BUF_SIZE: usize = 4096;
/// Chip samples between queued register writes.
///
/// The spacing is an emulator convention, much slower than the chip's bus.
pub const WRITE_BUF_DELAY: u32 = 2;

/// No operator: an index field with this value reads as silence.
pub const OP_NONE: u8 = 0xFF;
/// [`Operator::mod_source`] only: the operator's own feedback value.
pub const MOD_OWN_FB: u8 = 0xFE;
/// Channel cannot pair. Used on channels 6-8 and 15-17.
pub const CH_NONE: u8 = 0xFF;

/// Status register: IRQ flag (bit 7).
pub const STATUS_IRQ: u8 = 1 << 7;
/// Status register: timer 1 overflow (bit 6).
pub const STATUS_TIMER1: u8 = 1 << 6;
/// Status register: timer 2 overflow (bit 5).
pub const STATUS_TIMER2: u8 = 1 << 5;

/// Envelope generator stage of an operator.
///
/// ABI-identical to a C `int`. Named constants cover the values defined by
/// opal. An unknown value from a future release stays representable.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EnvelopeStage(pub c_int);

impl EnvelopeStage {
    /// Envelope is idle / silent.
    ///
    /// Defined by the C header. The current opal core never stores this value.
    /// Idle operators sit in [`Self::RELEASE`] at full attenuation.
    pub const OFF: Self = Self(-1);
    /// Attack phase.
    pub const ATTACK: Self = Self(0);
    /// Decay phase.
    pub const DECAY: Self = Self(1);
    /// Sustain phase.
    pub const SUSTAIN: Self = Self(2);
    /// Release phase.
    pub const RELEASE: Self = Self(3);

    /// Returns a short name for a known stage, or `None` for an unknown value.
    #[must_use]
    pub const fn name(self) -> Option<&'static str> {
        match self.0 {
            -1 => Some("off"),
            0 => Some("attack"),
            1 => Some("decay"),
            2 => Some("sustain"),
            3 => Some("release"),
            _ => None,
        }
    }
}

impl fmt::Display for EnvelopeStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.name() {
            Some(name) => f.write_str(name),
            None => write!(f, "EnvelopeStage({})", self.0),
        }
    }
}

impl From<c_int> for EnvelopeStage {
    #[inline]
    fn from(value: c_int) -> Self {
        Self(value)
    }
}

impl From<EnvelopeStage> for c_int {
    #[inline]
    fn from(value: EnvelopeStage) -> Self {
        value.0
    }
}

/// Current role of a channel.
///
/// ABI-identical to a C `int`. Named constants cover the values defined by
/// opal. An unknown value from a future release stays representable.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ChannelType(pub c_int);

impl ChannelType {
    /// Two-operator melodic channel.
    pub const TWO_OP: Self = Self(0);
    /// Primary half of a four-operator pair.
    pub const FOUR_OP: Self = Self(1);
    /// Secondary half of a four-operator pair.
    pub const FOUR_OP2: Self = Self(2);
    /// Rhythm-mode percussion channel.
    pub const DRUM: Self = Self(3);

    /// Returns a short name for a known type, or `None` for an unknown value.
    #[must_use]
    pub const fn name(self) -> Option<&'static str> {
        match self.0 {
            0 => Some("2op"),
            1 => Some("4op"),
            2 => Some("4op2"),
            3 => Some("drum"),
            _ => None,
        }
    }
}

impl fmt::Display for ChannelType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.name() {
            Some(name) => f.write_str(name),
            None => write!(f, "ChannelType({})", self.0),
        }
    }
}

impl From<c_int> for ChannelType {
    #[inline]
    fn from(value: c_int) -> Self {
        Self(value)
    }
}

impl From<ChannelType> for c_int {
    #[inline]
    fn from(value: ChannelType) -> Self {
        value.0
    }
}

/// One stereo 16-bit PCM sample.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct StereoSample {
    pub left: i16,
    pub right: i16,
}

impl StereoSample {
    /// Creates a stereo sample from left and right channels.
    #[inline]
    #[must_use]
    pub const fn new(left: i16, right: i16) -> Self {
        Self { left, right }
    }

    /// Returns true when both channels are zero.
    #[inline]
    #[must_use]
    pub const fn is_silent(self) -> bool {
        self.left == 0 && self.right == 0
    }
}

impl From<(i16, i16)> for StereoSample {
    #[inline]
    fn from((left, right): (i16, i16)) -> Self {
        Self { left, right }
    }
}

impl From<StereoSample> for (i16, i16) {
    #[inline]
    fn from(sample: StereoSample) -> Self {
        (sample.left, sample.right)
    }
}

/// One entry in the buffered register-write queue.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueuedWrite {
    pub reg_num: u16,
    pub value: u8,
}

/// One FM operator, mapping to one OPL3 slot.
///
/// Melodic channel `ch` uses `op[modulator_slot(ch)]` as its modulator and
/// `op[carrier_slot(ch)]` as its carrier. In 4-op mode the paired channel
/// contributes slot + 6 and slot + 9. All cross references are indices into
/// [`ffi::Opal::op`] and [`ffi::Opal::chan`], so a copied instance is fully
/// self-contained.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Operator {
    pub envelope_stage: EnvelopeStage,
    /// Current total attenuation (envelope + output level + KSL + tremolo)
    /// in 0.1875 dB steps, where 0 is loudest and 511 or more is silence.
    pub eg_out: u16,
    /// Nonzero while keyed on: bit 0 is normal key on, bit 1 is rhythm key on.
    pub key: u8,
    /// Phase modulation input: an index into [`ffi::Opal::op`] whose `out` is read,
    /// [`MOD_OWN_FB`] for the operator's own feedback, or [`OP_NONE`] for none.
    pub mod_source: u8,
    pub out: i16,
    pub phase: u32,
    pub envelope: u16,
    pub tremolo: u8,
    pub vibrato: u8,
    pub sustain_hold: u8,
    pub key_scale_rate: u8,
    pub multiple: u8,
    pub key_scale_level: u8,
    pub total_level: u8,
    pub attack_rate: u8,
    pub decay_rate: u8,
    pub sustain_level: u8,
    pub release_rate: u8,
    pub waveform: u8,
}

impl Operator {
    /// Returns true when the operator is keyed on by either normal or rhythm key-on.
    #[inline]
    #[must_use]
    pub const fn is_keyed_on(self) -> bool {
        self.key != 0
    }

    /// Returns true when total attenuation is below the silence threshold of 511.
    ///
    /// After init, operators are in [`EnvelopeStage::RELEASE`] with
    /// [`Self::eg_out`] at or above 511, so this is false until a key-on
    /// lowers the envelope. [`EnvelopeStage::OFF`] is not written by the
    /// current core.
    #[inline]
    #[must_use]
    pub const fn is_active(self) -> bool {
        self.eg_out < 511
    }
}

/// A single channel, which can contain two or more operators.
///
/// `op_slot` holds the indices of the channel's operators in [`ffi::Opal::op`]
/// ([`OP_NONE`] when absent). `pair_index` is the physical 4-op partner
/// (0+3, 1+4, 2+5, and the same on bank 1). Init pre-wires those pairs.
/// Channels that cannot pair (6-8, 15-17) use [`CH_NONE`].
/// [`Channel::chan_type`] says whether 4-op is active. `pair_index` stays
/// wired while the channel is still two-operator. `out_source` holds up to
/// four operator indices that this channel hears. An active 4-op pair stores
/// that whole list on the second channel. Each operator is mixed through its
/// own channel's speaker bits and pan. `key_on` holds the channel's B0h
/// key-on bit. `pair_connection` holds the second copy of the connection bit.
/// Registers CCh to CEh write that copy, and a 4-op pair reads it.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Channel {
    pub op_slot: [u8; 4],
    /// Physical 4-op partner.
    ///
    /// Pre-wired on capable channels even while [`Self::chan_type`] is
    /// [`ChannelType::TWO_OP`]. [`CH_NONE`] only on channels that cannot
    /// pair. [`Self::is_paired`] tests the active role, not this field.
    pub pair_index: u8,
    pub out_source: [u8; 4],
    pub chan_type: ChannelType,
    pub left_pan: u16,
    pub right_pan: u16,
    pub f_number: u16,
    pub block: u8,
    pub key_on: u8,
    pub feedback: u8,
    pub connection: u8,
    pub pair_connection: u8,
    /// Speaker enables. Bit 0 is the left speaker and bit 1 is the right.
    /// [`Opal::new`] sets both.
    pub output_enable: u8,
    pub algorithm: u8,
}

impl Channel {
    /// Returns true when this channel is currently a 4-op primary or secondary.
    #[inline]
    #[must_use]
    pub const fn is_paired(self) -> bool {
        self.chan_type.0 == ChannelType::FOUR_OP.0 || self.chan_type.0 == ChannelType::FOUR_OP2.0
    }
}

const CHANNEL_SLOTS: [usize; CHANNEL_COUNT] = [
    0, 1, 2, 6, 7, 8, 12, 13, 14, 18, 19, 20, 24, 25, 26, 30, 31, 32,
];

/// Index into [`ffi::Opal::op`] of the modulator slot for melodic channel `ch`
/// (0 to 8 is bank 0, 9 to 17 is bank 1).
///
/// # Panics
///
/// Panics if `ch >= CHANNEL_COUNT`.
#[inline]
#[must_use]
pub const fn modulator_slot(ch: usize) -> usize {
    CHANNEL_SLOTS[ch]
}

/// Index into [`ffi::Opal::op`] of the carrier slot for melodic channel `ch`.
///
/// # Panics
///
/// Panics if `ch >= CHANNEL_COUNT`.
#[inline]
#[must_use]
pub const fn carrier_slot(ch: usize) -> usize {
    CHANNEL_SLOTS[ch] + 3
}

/// An emulated OPL3 chip.
///
/// The state holds no pointers: all internal references are indices, so an
/// instance is a plain value. Clone it, assign it, or relocate it freely. A
/// clone is a complete save state.
///
/// `Opal` derefs to the raw mirror [`ffi::Opal`], so its fields read directly,
/// as in `chip.op[3].eg_out`. Safe code cannot write them, because the C core
/// trusts several of them as array indices and shift counts.
/// [`Opal::raw_mut`] gives write access under an `unsafe` contract.
///
/// ```compile_fail
/// let mut chip = opal::Opal::new(44_100);
/// chip.op[3].multiple = 20; // error: cannot assign through `Deref`
/// ```
///
/// The struct is about 18 KiB. Prefer [`Opal::boxed`] when keeping it off the
/// stack matters.
#[repr(transparent)]
#[derive(Clone)]
pub struct Opal {
    raw: ffi::Opal,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Opal>();
};

impl Deref for Opal {
    type Target = ffi::Opal;

    #[inline]
    fn deref(&self) -> &ffi::Opal {
        &self.raw
    }
}

impl Opal {
    /// Returns an initialized instance at the given output sample rate in hertz.
    ///
    /// The chip state is about 18 KiB. For stack-sensitive call sites use
    /// [`Opal::boxed`] instead.
    ///
    /// A rate of `0` selects [`OPL3_SAMPLE_RATE`]. Rates above
    /// `i32::MAX - OPL3_SAMPLE_RATE as i32` clamp to that limit. A `u32` that
    /// does not fit in a C `int` is passed as `c_int::MAX`, which the core
    /// then clamps.
    #[must_use]
    pub fn new(sample_rate_hz: u32) -> Self {
        let mut chip = MaybeUninit::<Self>::uninit();
        // Safety: Opal is a transparent wrapper, and opalInit fully initializes it.
        unsafe {
            ffi::opalInit(chip.as_mut_ptr().cast(), c_sample_rate(sample_rate_hz));
            chip.assume_init()
        }
    }

    /// Allocates and initializes an instance on the heap.
    ///
    /// Prefer this over [`Opal::new`] when the ~18 KiB chip state should not
    /// live on the stack.
    #[must_use]
    pub fn boxed(sample_rate_hz: u32) -> Box<Self> {
        let mut chip = Box::<Self>::new_uninit();
        // Safety: Opal is a transparent wrapper, and opalInit fully initializes
        // it before assume_init.
        unsafe {
            ffi::opalInit(chip.as_mut_ptr().cast(), c_sample_rate(sample_rate_hz));
            chip.assume_init()
        }
    }

    /// Returns write access to the raw state.
    ///
    /// Reading needs no `unsafe`: `Opal` derefs to [`ffi::Opal`].
    ///
    /// # Safety
    ///
    /// The C core uses some fields unchecked as array indices, shift counts,
    /// and factors in 32-bit math. When the borrow ends, the state must still
    /// have:
    ///
    /// - `sample_rate` in `1..=i32::MAX - 49716`
    /// - `queue_head` below [`WRITE_BUF_SIZE`]
    /// - `latched_register` below 0x200
    /// - each operator's `multiple` below 16
    /// - each channel's `f_number` below 1024, `block` and `feedback` below 8,
    ///   `connection` at 0 or 1, and `left_pan` and `right_pan` at most 256
    /// - every `op_slot`, `pair_index`, and `algorithm` as the core last set it
    ///
    /// Other fields may hold any value. Assigning the state of another `Opal`,
    /// as in `*chip.raw_mut() = (*other).clone()`, is always valid.
    #[inline]
    pub unsafe fn raw_mut(&mut self) -> &mut ffi::Opal {
        &mut self.raw
    }

    /// Wraps a raw state, such as a copy taken with `(*chip).clone()`.
    ///
    /// # Safety
    ///
    /// `raw` must meet the conditions listed on [`Opal::raw_mut`]. A copy of
    /// another instance's state does.
    #[inline]
    #[must_use]
    pub unsafe fn from_raw(raw: ffi::Opal) -> Self {
        Self { raw }
    }

    /// Changes the output sample rate of an initialized instance.
    ///
    /// A rate of `0` selects [`OPL3_SAMPLE_RATE`]. Rates above
    /// `i32::MAX - OPL3_SAMPLE_RATE as i32` clamp to that limit. A `u32` that
    /// does not fit in a C `int` is passed as `c_int::MAX`, which the core
    /// then clamps. The write queue and the output history stay in place.
    /// The resampler phase in [`ffi::Opal::sample_accum`] resets to zero, so
    /// the next [`Opal::sample`] does not clock the chip, as after
    /// [`Opal::new`].
    #[inline]
    pub fn set_sample_rate(&mut self, sample_rate_hz: u32) {
        // Safety: self is a valid initialized Opal instance.
        unsafe { ffi::opalSetSampleRate(&raw mut self.raw, c_sample_rate(sample_rate_hz)) }
    }

    /// Writes a register on the current chip sample.
    ///
    /// Writes made before the chip has been clocked share the first generated
    /// sample. See [`Opal::sample`].
    #[inline]
    pub fn write_reg(&mut self, reg: u16, value: u8) {
        // Safety: self is a valid initialized Opal instance.
        unsafe { ffi::opalWriteReg(&raw mut self.raw, reg, value) }
    }

    /// Writes many registers immediately, in iterator order.
    #[inline]
    pub fn write_regs(&mut self, regs: impl IntoIterator<Item = (u16, u8)>) {
        for (reg, value) in regs {
            self.write_reg(reg, value);
        }
    }

    /// Queues a register write.
    ///
    /// Queued writes land at least [`WRITE_BUF_DELAY`] chip samples apart, so
    /// a key-off followed by a key-on still restarts the envelope. The spacing
    /// is an emulator convention, much slower than the chip's bus, so a long
    /// burst falls behind. When the queue already holds `WRITE_BUF_SIZE - 1`
    /// writes, the call applies the oldest one at once to make room, and the
    /// rest keep their spacing. Writes pushed out between two samples land
    /// on the same sample.
    #[inline]
    pub fn write_reg_buffered(&mut self, reg: u16, value: u8) {
        // Safety: self is a valid initialized Opal instance.
        unsafe { ffi::opalWriteRegBuffered(&raw mut self.raw, reg, value) }
    }

    /// Queues many register writes, in iterator order.
    #[inline]
    pub fn write_regs_buffered(&mut self, regs: impl IntoIterator<Item = (u16, u8)>) {
        for (reg, value) in regs {
            self.write_reg_buffered(reg, value);
        }
    }

    /// Applies any queued register writes immediately.
    #[inline]
    pub fn flush_write_buf(&mut self) {
        // Safety: self is a valid initialized Opal instance.
        unsafe { ffi::opalFlushWriteBuf(&raw mut self.raw) }
    }

    /// Sets the panning level for a channel: 0 left, 64 middle, 127 right.
    /// Values above 127 clamp to 127.
    ///
    /// `ch` is 0 to 17, or 0 to 8 with bit 8 set for the second bank. In a
    /// four-operator pair each channel pans its own two operators.
    #[inline]
    pub fn pan(&mut self, ch: u16, level: u8) {
        // Safety: self is a valid initialized Opal instance.
        unsafe { ffi::opalPan(&raw mut self.raw, ch, level) }
    }

    /// Generates one stereo 16-bit PCM sample.
    ///
    /// The first call after [`Opal::new`] or [`Opal::set_sample_rate`] does
    /// not clock the chip. Later calls interpolate between the two latest
    /// chip samples, so the output trails the chip by two samples, even at
    /// [`OPL3_SAMPLE_RATE`].
    #[inline]
    #[must_use]
    pub fn sample(&mut self) -> StereoSample {
        let mut out = StereoSample::default();
        // Safety: self is valid. Out pointers refer to local storage.
        unsafe {
            ffi::opalSample(&raw mut self.raw, &raw mut out.left, &raw mut out.right);
        }
        out
    }

    /// Fills a buffer with interleaved stereo frames (`L, R, L, R, ...`).
    ///
    /// # Panics
    ///
    /// Panics if `interleaved.len()` is not a multiple of 2.
    pub fn render(&mut self, interleaved: &mut [i16]) {
        let (frames, remainder) = interleaved.as_chunks_mut::<2>();
        assert!(
            remainder.is_empty(),
            "interleaved buffer length must be a multiple of 2"
        );
        for frame in frames {
            // Safety: self is valid. Frame elements are distinct mutable slots.
            unsafe {
                ffi::opalSample(&raw mut self.raw, &raw mut frame[0], &raw mut frame[1]);
            }
        }
    }

    /// Fills `frames` with consecutive stereo samples.
    pub fn render_stereo(&mut self, frames: &mut [StereoSample]) {
        for frame in frames {
            *frame = self.sample();
        }
    }

    /// Reads the chip status register.
    ///
    /// Bit 7 is IRQ, bit 6 is timer 1 overflow, and bit 5 is timer 2 overflow.
    /// A flag stays set until a reset write (bit 7 of register 4) or a write
    /// that sets that timer's mask bit. A masked timer sets neither its flag
    /// nor IRQ. See [`STATUS_IRQ`], [`STATUS_TIMER1`], and [`STATUS_TIMER2`].
    #[inline]
    #[must_use]
    pub fn read_status(&self) -> u8 {
        // Safety: opalReadStatus only reads the status byte.
        unsafe { ffi::opalReadStatus((&raw const self.raw).cast_mut()) }
    }
}

fn c_sample_rate(sample_rate_hz: u32) -> c_int {
    c_int::try_from(sample_rate_hz).unwrap_or(c_int::MAX)
}

impl fmt::Debug for Opal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.raw, f)
    }
}

/// Raw C API, matching `include/opal/opal.h` one for one.
///
/// Prefer [`crate::Opal`] and its methods unless you need the C surface
/// directly. Every function except [`opalInit`](ffi::opalInit), which takes
/// uninitialized memory, requires a state that meets the conditions listed on
/// [`crate::Opal::raw_mut`].
pub mod ffi {
    use super::{
        CHANNEL_COUNT, CHANNELS_PER_BANK, Channel, FEEDBACK_DEPTH, OPERATOR_COUNT, Operator,
        QueuedWrite, WRITE_BUF_SIZE,
    };
    use core::ffi::c_int;
    use core::fmt;

    /// Raw mirror of the C `Opal` struct.
    ///
    /// [`crate::Opal`] derefs to this, so every field is readable from safe
    /// code. Building or editing one is safe too, but it reaches the C core
    /// only through `unsafe` code: [`crate::Opal::from_raw`],
    /// [`crate::Opal::raw_mut`], or the functions in this module.
    #[repr(C)]
    #[derive(Clone)]
    pub struct Opal {
        pub sample_rate: i32,
        pub sample_accum: i32,
        pub last_output: [i16; 2],
        pub curr_output: [i16; 2],
        pub chan: [Channel; CHANNEL_COUNT],
        pub op: [Operator; OPERATOR_COUNT],
        pub timer: [u8; 2],
        pub timer_control: u8,
        pub timer_count: [u16; 2],
        pub status: u8,
        pub new_mode: u8,
        pub pair_enable: u8,
        pub rhythm_mode: u8,
        pub note_select: u8,
        pub tremolo_depth: u8,
        pub vibrato_depth: u8,
        pub wave_select_enable: u8,
        pub composite_sine: u8,
        pub tremolo_position: u8,
        pub tremolo_level: u8,
        pub latched_value: u8,
        pub latched_register: u16,
        pub sample_counter: u16,
        pub hi_hat_phase: u16,
        pub cymbal_phase: u16,
        pub feedback_history: [[i16; FEEDBACK_DEPTH]; CHANNELS_PER_BANK],
        pub noise: u32,
        pub pending_left: i32,
        pub chip_samples: u64,
        pub next_due: u64,
        pub queue_head: u16,
        pub queue_count: u16,
        pub queue: [QueuedWrite; WRITE_BUF_SIZE],
    }

    impl fmt::Debug for Opal {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Opal")
                .field("sample_rate", &self.sample_rate)
                .field("new_mode", &self.new_mode)
                .field("rhythm_mode", &self.rhythm_mode)
                .field("status", &self.status)
                .finish_non_exhaustive()
        }
    }

    unsafe extern "C" {
        /// Fully initializes `*opal` at `sample_rate` hertz.
        ///
        /// # Safety
        ///
        /// `opal` must be valid for writes of `size_of::<Opal>()` bytes.
        pub fn opalInit(opal: *mut Opal, sample_rate: c_int);

        /// Changes the sample rate of an initialized instance.
        ///
        /// # Safety
        ///
        /// `opal` must point to an [`Opal`] that meets the conditions listed
        /// on [`crate::Opal::raw_mut`].
        pub fn opalSetSampleRate(opal: *mut Opal, sample_rate: c_int);

        /// Writes a register immediately.
        ///
        /// # Safety
        ///
        /// `opal` must point to an [`Opal`] that meets the conditions listed
        /// on [`crate::Opal::raw_mut`].
        pub fn opalWriteReg(opal: *mut Opal, reg_num: u16, val: u8);

        /// Queues a register write.
        ///
        /// # Safety
        ///
        /// `opal` must point to an [`Opal`] that meets the conditions listed
        /// on [`crate::Opal::raw_mut`].
        pub fn opalWriteRegBuffered(opal: *mut Opal, reg_num: u16, val: u8);

        /// Applies any queued register writes immediately.
        ///
        /// # Safety
        ///
        /// `opal` must point to an [`Opal`] that meets the conditions listed
        /// on [`crate::Opal::raw_mut`].
        pub fn opalFlushWriteBuf(opal: *mut Opal);

        /// Sets per-channel panning.
        ///
        /// # Safety
        ///
        /// `opal` must point to an [`Opal`] that meets the conditions listed
        /// on [`crate::Opal::raw_mut`].
        pub fn opalPan(opal: *mut Opal, channel: u16, pan: u8);

        /// Writes one stereo sample to `left` and `right`.
        ///
        /// # Safety
        ///
        /// `opal` must point to an [`Opal`] that meets the conditions listed
        /// on [`crate::Opal::raw_mut`]. `left` and `right` must be valid for
        /// writes.
        pub fn opalSample(opal: *mut Opal, left: *mut i16, right: *mut i16);

        /// Reads the status register. The C function takes `*mut` but does not write.
        ///
        /// # Safety
        ///
        /// `opal` must point to an [`Opal`] that meets the conditions listed
        /// on [`crate::Opal::raw_mut`].
        pub fn opalReadStatus(opal: *mut Opal) -> u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::{offset_of, size_of};

    #[link(name = "opal_abi", kind = "static")]
    unsafe extern "C" {
        static opal_abi_sizes: [usize; 4];
        static opal_abi_counts: [usize; 4];
        static opal_abi_version: [c_int; 4];
        static opal_abi_constants: [c_int; 19];
        static opal_abi_queued_write_offsets: [usize; 2];
        static opal_abi_operator_offsets: [usize; 19];
        static opal_abi_channel_offsets: [usize; 14];
        static opal_abi_opal_offsets: [usize; 33];
        static opal_abi_feedback_history_row: usize;
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn struct_layouts_match_the_c_compiler() {
        // Safety: symbols are defined by abi_check.c, linked for tests only.
        unsafe {
            assert_eq!(opal_abi_counts[0], 2);
            assert_eq!(opal_abi_counts[1], 19);
            assert_eq!(opal_abi_counts[2], 14);
            assert_eq!(opal_abi_counts[3], 33);

            assert_eq!(size_of::<QueuedWrite>(), opal_abi_sizes[0]);
            assert_eq!(size_of::<Operator>(), opal_abi_sizes[1]);
            assert_eq!(size_of::<Channel>(), opal_abi_sizes[2]);
            assert_eq!(size_of::<ffi::Opal>(), opal_abi_sizes[3]);
            assert_eq!(size_of::<Opal>(), opal_abi_sizes[3]);
            assert_eq!(
                size_of::<[i16; FEEDBACK_DEPTH]>(),
                opal_abi_feedback_history_row
            );

            let queued_write = [
                offset_of!(QueuedWrite, reg_num),
                offset_of!(QueuedWrite, value),
            ];
            assert_eq!(queued_write, opal_abi_queued_write_offsets);

            let operator = [
                offset_of!(Operator, envelope_stage),
                offset_of!(Operator, eg_out),
                offset_of!(Operator, key),
                offset_of!(Operator, mod_source),
                offset_of!(Operator, out),
                offset_of!(Operator, phase),
                offset_of!(Operator, envelope),
                offset_of!(Operator, tremolo),
                offset_of!(Operator, vibrato),
                offset_of!(Operator, sustain_hold),
                offset_of!(Operator, key_scale_rate),
                offset_of!(Operator, multiple),
                offset_of!(Operator, key_scale_level),
                offset_of!(Operator, total_level),
                offset_of!(Operator, attack_rate),
                offset_of!(Operator, decay_rate),
                offset_of!(Operator, sustain_level),
                offset_of!(Operator, release_rate),
                offset_of!(Operator, waveform),
            ];
            assert_eq!(operator, opal_abi_operator_offsets);

            let channel = [
                offset_of!(Channel, op_slot),
                offset_of!(Channel, pair_index),
                offset_of!(Channel, out_source),
                offset_of!(Channel, chan_type),
                offset_of!(Channel, left_pan),
                offset_of!(Channel, right_pan),
                offset_of!(Channel, f_number),
                offset_of!(Channel, block),
                offset_of!(Channel, key_on),
                offset_of!(Channel, feedback),
                offset_of!(Channel, connection),
                offset_of!(Channel, pair_connection),
                offset_of!(Channel, output_enable),
                offset_of!(Channel, algorithm),
            ];
            assert_eq!(channel, opal_abi_channel_offsets);

            let opal = [
                offset_of!(ffi::Opal, sample_rate),
                offset_of!(ffi::Opal, sample_accum),
                offset_of!(ffi::Opal, last_output),
                offset_of!(ffi::Opal, curr_output),
                offset_of!(ffi::Opal, chan),
                offset_of!(ffi::Opal, op),
                offset_of!(ffi::Opal, timer),
                offset_of!(ffi::Opal, timer_control),
                offset_of!(ffi::Opal, timer_count),
                offset_of!(ffi::Opal, status),
                offset_of!(ffi::Opal, new_mode),
                offset_of!(ffi::Opal, pair_enable),
                offset_of!(ffi::Opal, rhythm_mode),
                offset_of!(ffi::Opal, note_select),
                offset_of!(ffi::Opal, tremolo_depth),
                offset_of!(ffi::Opal, vibrato_depth),
                offset_of!(ffi::Opal, wave_select_enable),
                offset_of!(ffi::Opal, composite_sine),
                offset_of!(ffi::Opal, tremolo_position),
                offset_of!(ffi::Opal, tremolo_level),
                offset_of!(ffi::Opal, latched_value),
                offset_of!(ffi::Opal, latched_register),
                offset_of!(ffi::Opal, sample_counter),
                offset_of!(ffi::Opal, hi_hat_phase),
                offset_of!(ffi::Opal, cymbal_phase),
                offset_of!(ffi::Opal, feedback_history),
                offset_of!(ffi::Opal, noise),
                offset_of!(ffi::Opal, pending_left),
                offset_of!(ffi::Opal, chip_samples),
                offset_of!(ffi::Opal, next_due),
                offset_of!(ffi::Opal, queue_head),
                offset_of!(ffi::Opal, queue_count),
                offset_of!(ffi::Opal, queue),
            ];
            assert_eq!(opal, opal_abi_opal_offsets);
        }
    }

    #[test]
    fn version_macros_match_the_c_header() {
        // Safety: symbols are defined by abi_check.c, linked for tests only.
        unsafe {
            assert_eq!(opal_abi_version[0], VERSION_MAJOR as c_int);
            assert_eq!(opal_abi_version[1], VERSION_MINOR as c_int);
            assert_eq!(opal_abi_version[2], VERSION_PATCH as c_int);
            assert_eq!(opal_abi_version[3], VERSION as c_int);
        }
        assert_eq!(VERSION_MAJOR, 4);
        assert_eq!(VERSION_MINOR, 0);
        assert_eq!(VERSION_PATCH, 0);
        assert_eq!(VERSION, 40_000);
    }

    #[test]
    fn constants_match_the_c_header() {
        let binding = [
            OPL3_SAMPLE_RATE as c_int,
            CHANNEL_COUNT as c_int,
            CHANNELS_PER_BANK as c_int,
            OPERATOR_COUNT as c_int,
            FEEDBACK_DEPTH as c_int,
            WRITE_BUF_SIZE as c_int,
            WRITE_BUF_DELAY as c_int,
            c_int::from(OP_NONE),
            c_int::from(MOD_OWN_FB),
            c_int::from(CH_NONE),
            EnvelopeStage::OFF.0,
            EnvelopeStage::ATTACK.0,
            EnvelopeStage::DECAY.0,
            EnvelopeStage::SUSTAIN.0,
            EnvelopeStage::RELEASE.0,
            ChannelType::TWO_OP.0,
            ChannelType::FOUR_OP.0,
            ChannelType::FOUR_OP2.0,
            ChannelType::DRUM.0,
        ];
        // Safety: symbols are defined by abi_check.c, linked for tests only.
        let header = unsafe { opal_abi_constants };
        assert_eq!(binding, header);
    }

    const TEST_VOICE: &[(u16, u8)] = &[
        (0x105, 0x01),
        (0x20, 0x21),
        (0x40, 0x3F),
        (0x60, 0xF0),
        (0x80, 0x0F),
        (0x23, 0x21),
        (0x43, 0x00),
        (0x63, 0xF0),
        (0x83, 0x0F),
        (0xC0, 0x31),
        (0xA0, 0x44),
        (0xB0, 0x32),
    ];

    fn channel_energy(frames: &[i16]) -> (u64, u64) {
        frames
            .as_chunks::<2>()
            .0
            .iter()
            .fold((0, 0), |(left, right), frame| {
                (
                    left + u64::from(frame[0].unsigned_abs()),
                    right + u64::from(frame[1].unsigned_abs()),
                )
            })
    }

    #[test]
    fn initialized_chip_outputs_silence() {
        let mut chip = Opal::new(OPL3_SAMPLE_RATE);
        for _ in 0..256 {
            assert!(chip.sample().is_silent());
        }
        for ch in &chip.chan {
            assert_eq!(ch.chan_type, ChannelType::TWO_OP);
            assert!(!ch.is_paired());
            assert_eq!(ch.output_enable, 3);
        }
        for op in &chip.op {
            assert!(!op.is_keyed_on());
            assert!(!op.is_active());
            assert_eq!(op.envelope_stage, EnvelopeStage::RELEASE);
            assert_eq!(op.eg_out, 0x1FF);
        }
        for (i, ch) in chip.chan.iter().enumerate() {
            let bank_pos = i % 9;
            if bank_pos < 3 {
                assert_eq!(ch.pair_index, (i + 3) as u8);
            } else if bank_pos < 6 {
                assert_eq!(ch.pair_index, (i - 3) as u8);
            } else {
                assert_eq!(ch.pair_index, CH_NONE);
            }
        }
    }

    #[test]
    fn four_operator_pairing_follows_register_104h_alone() {
        let mut chip = Opal::new(OPL3_SAMPLE_RATE);

        chip.write_reg(0x105, 0x01);
        chip.write_reg(0x104, 0x01);

        assert_eq!(chip.new_mode, 1);
        assert_eq!(chip.pair_enable, 1);
        assert_eq!(chip.chan[0].chan_type, ChannelType::FOUR_OP);
        assert_eq!(chip.chan[3].chan_type, ChannelType::FOUR_OP2);
        assert_eq!(chip.chan[0].pair_index, 3);
        assert_eq!(chip.chan[3].pair_index, 0);
        assert!(chip.chan[0].is_paired());
        assert!(chip.chan[3].is_paired());
        assert!(!chip.chan[1].is_paired());
        let paired0 = chip.chan[0];
        let paired3 = chip.chan[3];

        chip.write_reg(0x105, 0x00);
        assert_eq!(chip.new_mode, 0);
        assert_eq!(chip.chan[0].chan_type, ChannelType::FOUR_OP);
        assert_eq!(chip.chan[3].chan_type, ChannelType::FOUR_OP2);
        assert_eq!(chip.chan[0].pair_index, 3);
        assert_eq!(chip.chan[3].pair_index, 0);

        chip.write_reg(0xC0, 0x00);
        assert_eq!(chip.chan[0], paired0);
        assert_eq!(chip.chan[3], paired3);

        chip.write_reg(0x104, 0x00);
        assert_eq!(chip.pair_enable, 1);
        assert_eq!(chip.chan[0].chan_type, ChannelType::FOUR_OP);

        chip.write_reg(0x105, 0x01);
        chip.write_reg(0x104, 0x00);
        assert_eq!(chip.pair_enable, 0);
        assert_eq!(chip.chan[0].chan_type, ChannelType::TWO_OP);
        assert_eq!(chip.chan[3].chan_type, ChannelType::TWO_OP);
        assert_eq!(chip.chan[0].pair_index, 3);
        assert_eq!(chip.chan[3].pair_index, 0);
        assert!(!chip.chan[0].is_paired());
        assert!(!chip.chan[3].is_paired());
    }

    #[test]
    fn clearing_new_leaves_bank_1_playing() {
        let mut chip = Opal::boxed(OPL3_SAMPLE_RATE);
        let bank1_voice = [
            (0x105, 0x01),
            (0x120, 0x21),
            (0x140, 0x3F),
            (0x160, 0xF0),
            (0x180, 0x0F),
            (0x123, 0x21),
            (0x143, 0x00),
            (0x163, 0xF0),
            (0x183, 0x0F),
            (0x1C0, 0x31),
            (0x1A0, 0x44),
            (0x1B0, 0x32),
        ];
        chip.write_regs(bank1_voice);

        assert_eq!(chip.new_mode, 1);
        assert_eq!(chip.op[modulator_slot(9)].multiple, 1);

        let mut frames = [0i16; 4096];
        chip.render(&mut frames);
        let peak_on = frames.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        assert!(peak_on > 1000, "peak_on was {peak_on}");

        chip.write_reg(0x105, 0x00);
        assert_eq!(chip.new_mode, 0);
        assert_eq!(chip.op[modulator_slot(9)].multiple, 1);
        assert_eq!(chip.chan[9].output_enable, 3);

        chip.render(&mut frames);
        chip.render(&mut frames);
        let peak_off = frames.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        assert!(peak_off > 1000, "peak_off was {peak_off}");
    }

    #[test]
    fn bank_1_writes_land_in_bank_0_while_new_is_clear() {
        let mut chip = Opal::new(OPL3_SAMPLE_RATE);
        chip.write_reg(0x120, 0x0F);
        assert_eq!(chip.new_mode, 0);
        assert_eq!(chip.op[0].multiple, 0x0F);
        assert_eq!(chip.op[modulator_slot(9)].multiple, 0);

        chip.write_reg(0x105, 0x01);
        assert_eq!(chip.op[0].multiple, 0x0F);
        chip.write_reg(0x120, 0x03);
        assert_eq!(chip.op[0].multiple, 0x0F);
        assert_eq!(chip.op[modulator_slot(9)].multiple, 3);
    }

    #[test]
    fn a_voice_is_audible_without_a_c0_write() {
        let mut chip = Opal::boxed(OPL3_SAMPLE_RATE);
        chip.write_regs(TEST_VOICE.iter().copied().filter(|&(reg, _)| reg != 0xC0));

        assert_eq!(chip.new_mode, 1);
        assert_eq!(chip.chan[0].output_enable, 3);

        let mut frames = [0i16; 4096];
        chip.render(&mut frames);
        let peak = frames.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        assert!(peak > 1000, "peak was {peak}");
    }

    #[test]
    fn c0_speaker_bits_apply_at_write_time() {
        let mut chip = Opal::new(OPL3_SAMPLE_RATE);
        chip.write_reg(0xC0, 0x10);
        assert_eq!(chip.new_mode, 0);
        assert_eq!(chip.chan[0].output_enable, 3);

        chip.write_reg(0x105, 0x01);
        chip.write_reg(0xC0, 0x10);
        assert_eq!(chip.chan[0].output_enable, 1);
    }

    #[test]
    fn waveforms_above_3_are_stored_only_while_new_is_set() {
        let mut chip = Opal::new(OPL3_SAMPLE_RATE);
        chip.write_reg(0xE0, 0x07);
        assert_eq!(chip.new_mode, 0);
        assert_eq!(chip.op[0].waveform, 3);

        chip.write_reg(0x105, 0x01);
        chip.write_reg(0xE0, 0x07);
        assert_eq!(chip.op[0].waveform, 7);
    }

    #[test]
    fn changing_new_stores_only_the_latched_register_again() {
        let mut chip = Opal::new(OPL3_SAMPLE_RATE);
        chip.write_reg(0xC0, 0x10);
        chip.write_reg(0xE0, 0x07);
        assert_eq!(chip.latched_register, 0xE0);
        assert_eq!(chip.latched_value, 0x07);
        assert_eq!(chip.chan[0].output_enable, 3);
        assert_eq!(chip.op[0].waveform, 3);

        chip.write_reg(0x105, 0x01);
        assert_eq!(chip.chan[0].output_enable, 3);
        assert_eq!(chip.op[0].waveform, 7);

        chip.write_reg(0xC0, 0x10);
        assert_eq!(chip.chan[0].output_enable, 1);
        chip.write_reg(0x105, 0x00);
        assert_eq!(chip.chan[0].output_enable, 3);
        assert_eq!(chip.op[0].waveform, 7);
    }

    #[test]
    fn a_paired_second_channel_takes_key_on_from_the_first() {
        let mut chip = Opal::new(OPL3_SAMPLE_RATE);
        chip.write_reg(0x105, 0x01);
        chip.write_reg(0x104, 0x01);

        chip.write_reg(0xB3, 0x20);
        assert_eq!(chip.chan[3].key_on, 1);
        assert_eq!(chip.op[carrier_slot(3)].key, 0);

        chip.write_reg(0xB0, 0x20);
        assert_eq!(chip.op[carrier_slot(0)].key, 1);
        assert_eq!(chip.op[modulator_slot(3)].key, 1);
        assert_eq!(chip.op[carrier_slot(3)].key, 1);

        chip.write_reg(0xB0, 0x00);
        assert_eq!(chip.op[carrier_slot(3)].key, 0);

        chip.write_reg(0x104, 0x00);
        assert_eq!(chip.op[modulator_slot(3)].key, 1);
        assert_eq!(chip.op[carrier_slot(3)].key, 1);
    }

    #[test]
    fn channel_registers_answer_at_their_second_addresses() {
        let mut chip = Opal::new(OPL3_SAMPLE_RATE);
        chip.write_reg(0x105, 0x01);

        chip.write_reg(0xA9, 0x44);
        chip.write_reg(0xBA, 0x2E);
        chip.write_reg(0xC9, 0x31);
        assert_eq!(chip.chan[7].f_number, 0x44);
        assert_eq!(chip.chan[8].f_number, 0x200);
        assert_eq!(chip.chan[8].block, 3);
        assert_eq!(chip.chan[8].key_on, 1);
        assert_eq!(chip.chan[7].connection, 1);

        chip.write_reg(0xCC, 0x0B);
        assert_eq!(chip.chan[3].feedback, 5);
        assert_eq!(chip.chan[3].pair_connection, 1);
        assert_eq!(chip.chan[3].connection, 0);

        chip.write_reg(0x1CD, 0x03);
        assert_eq!(chip.chan[4].feedback, 1);
        assert_eq!(chip.chan[4].pair_connection, 1);
        assert_eq!(chip.chan[13].pair_connection, 0);
    }

    #[test]
    fn a_four_operator_pair_routes_by_the_connection_copy() {
        let mut chip = Opal::new(OPL3_SAMPLE_RATE);
        chip.write_reg(0x105, 0x01);
        chip.write_reg(0x104, 0x01);
        chip.write_reg(0xC0, 0x30);
        chip.write_reg(0xC3, 0x31);
        assert_eq!(chip.chan[3].pair_connection, 1);
        assert_eq!(chip.chan[3].out_source, [3, 9, OP_NONE, OP_NONE]);
        assert_eq!(chip.chan[0].out_source, [OP_NONE; 4]);
        assert_eq!(chip.op[6].mod_source, OP_NONE);
        assert_eq!(chip.op[9].mod_source, 6);

        chip.write_reg(0xCC, 0x00);
        assert_eq!(chip.chan[3].connection, 1);
        assert_eq!(chip.chan[3].pair_connection, 0);
        assert_eq!(chip.chan[3].out_source, [6, 9, OP_NONE, OP_NONE]);
        assert_eq!(chip.op[6].mod_source, 3);
        assert_eq!(chip.op[9].mod_source, OP_NONE);
    }

    #[test]
    fn a_masked_timer_sets_nothing_and_a_mask_clears_a_raised_flag() {
        let mut chip = Opal::new(OPL3_SAMPLE_RATE);
        chip.write_reg(0x02, 0xFF);
        chip.write_reg(0x04, 0x01);

        let mut frames = [0i16; 32];
        chip.render(&mut frames);
        assert_eq!(chip.read_status(), 0xC0);

        chip.write_reg(0x04, 0x41);
        assert_eq!(chip.read_status(), 0);

        chip.render(&mut frames);
        assert_eq!(chip.read_status(), 0);
    }

    #[test]
    fn keyed_on_voice_produces_audio_and_exposes_operator_state() {
        let mut chip = Opal::boxed(OPL3_SAMPLE_RATE);
        chip.write_regs(TEST_VOICE.iter().copied());

        let mut frames = [0i16; 8192];
        chip.render(&mut frames);

        let peak = frames.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        assert!(peak > 1000, "peak was {peak}");

        let carrier = chip.op[carrier_slot(0)];
        assert!(carrier.is_keyed_on());
        assert!(carrier.is_active());
        assert_eq!(chip.chan[0].op_slot[0], modulator_slot(0) as u8);
        assert_eq!(chip.chan[0].op_slot[1], carrier_slot(0) as u8);
        assert_eq!(chip.chan[0].chan_type, ChannelType::TWO_OP);
        assert_eq!(chip.chan[0].chan_type.name(), Some("2op"));
        assert!(carrier.envelope_stage.name().is_some());
        assert!(!chip.chan[0].is_paired());
    }

    #[test]
    fn a_clone_is_a_complete_save_state() {
        let mut chip = Opal::boxed(OPL3_SAMPLE_RATE);
        chip.write_regs(TEST_VOICE.iter().copied());
        let mut warmup = [0i16; 2048];
        chip.render(&mut warmup);

        let mut copy = chip.as_ref().clone();
        let mut original_frames = [0i16; 2048];
        let mut copy_frames = [0i16; 2048];
        chip.render(&mut original_frames);
        copy.render(&mut copy_frames);
        assert_eq!(original_frames, copy_frames);
    }

    #[test]
    fn a_raw_copy_wraps_back_into_a_working_chip() {
        let mut chip = Opal::boxed(OPL3_SAMPLE_RATE);
        chip.write_regs(TEST_VOICE.iter().copied());
        let mut warmup = [0i16; 2048];
        chip.render(&mut warmup);

        let raw: ffi::Opal = (**chip).clone();
        // Safety: raw is a copy of a live instance's state.
        let mut copy = Box::new(unsafe { Opal::from_raw(raw) });
        let mut original_frames = [0i16; 2048];
        let mut copy_frames = [0i16; 2048];
        chip.render(&mut original_frames);
        copy.render(&mut copy_frames);
        assert_eq!(original_frames, copy_frames);
    }

    #[test]
    fn buffered_writes_match_immediate_writes_after_flush() {
        let mut immediate = Opal::boxed(OPL3_SAMPLE_RATE);
        let mut buffered = Opal::boxed(OPL3_SAMPLE_RATE);

        immediate.write_regs(TEST_VOICE.iter().copied());
        buffered.write_regs_buffered(TEST_VOICE.iter().copied());
        buffered.flush_write_buf();

        let mut immediate_frames = [0i16; 2048];
        let mut buffered_frames = [0i16; 2048];
        immediate.render(&mut immediate_frames);
        buffered.render(&mut buffered_frames);
        assert_eq!(immediate_frames, buffered_frames);
    }

    #[test]
    fn a_full_write_queue_applies_only_the_oldest_write() {
        let mut chip = Opal::boxed(OPL3_SAMPLE_RATE);
        let _ = chip.sample();
        let _ = chip.sample();

        chip.write_reg_buffered(0x20, 0x01);
        chip.write_reg_buffered(0x21, 0x02);
        chip.write_reg_buffered(0x22, 0x03);
        chip.write_regs_buffered(core::iter::repeat_n((0xF5, 0x00), WRITE_BUF_SIZE - 4));
        assert_eq!(usize::from(chip.queue_count), WRITE_BUF_SIZE - 1);
        assert_eq!(chip.op[0].multiple, 0);

        let samples_at_overflow = chip.chip_samples;
        assert!(samples_at_overflow > 0);
        chip.write_reg_buffered(0xF5, 0x00);
        assert_eq!(usize::from(chip.queue_count), WRITE_BUF_SIZE - 1);
        assert_eq!(chip.op[0].multiple, 1);
        assert_eq!(chip.op[1].multiple, 0);
        assert_eq!(chip.op[2].multiple, 0);
        let due_after_overflow = chip.next_due;
        assert_eq!(
            due_after_overflow,
            samples_at_overflow + u64::from(WRITE_BUF_DELAY)
        );

        while chip.op[1].multiple == 0 {
            let _ = chip.sample();
        }
        assert_eq!(chip.op[1].multiple, 2);
        assert_eq!(chip.op[2].multiple, 0);
        assert_eq!(chip.chip_samples, due_after_overflow + 1);
        assert_eq!(
            chip.next_due,
            due_after_overflow + u64::from(WRITE_BUF_DELAY)
        );

        while chip.op[2].multiple == 0 {
            let _ = chip.sample();
        }
        assert_eq!(chip.op[2].multiple, 3);
        assert_eq!(
            chip.chip_samples,
            due_after_overflow + u64::from(WRITE_BUF_DELAY) + 1
        );
    }

    #[test]
    fn set_sample_rate_keeps_queued_writes() {
        let mut chip = Opal::new(OPL3_SAMPLE_RATE);
        chip.write_reg_buffered(0x20, 0x21);
        assert_eq!(chip.queue_count, 1);
        assert_eq!(chip.op[0].multiple, 0);

        chip.set_sample_rate(48_000);
        assert_eq!(chip.sample_rate, 48_000);
        assert_eq!(chip.queue_count, 1);
        assert_eq!(chip.op[0].multiple, 0);

        chip.flush_write_buf();
        assert_eq!(chip.queue_count, 0);
        assert_eq!(chip.op[0].multiple, 1);
    }

    #[test]
    fn resampler_interpolates_a_full_scale_step_without_overflowing() {
        let mut chip = Opal::boxed(44_100);
        // Safety: the core uses none of these fields as an index or a shift.
        let raw = unsafe { chip.raw_mut() };
        raw.sample_accum = 35281;
        raw.last_output = [8734, -8734];
        raw.curr_output = [-32768, 32767];

        let s = chip.sample();
        assert_eq!(s.left, -24468);
        assert_eq!(s.right, 24467);
        assert!(s.left > chip.curr_output[0] && s.left < chip.last_output[0]);
        assert!(s.right > chip.last_output[1] && s.right < chip.curr_output[1]);
    }

    #[test]
    fn pan_moves_output_between_stereo_channels() {
        let mut chip = Opal::boxed(OPL3_SAMPLE_RATE);
        chip.write_regs(TEST_VOICE.iter().copied());
        let mut frames = [0i16; 4096];

        chip.pan(0, 0);
        chip.render(&mut frames);
        let (hard_left_l, hard_left_r) = channel_energy(&frames);
        assert!(
            hard_left_l > hard_left_r * 4,
            "left={hard_left_l} right={hard_left_r}"
        );

        chip.pan(0, 127);
        chip.render(&mut frames);
        let (hard_right_l, hard_right_r) = channel_energy(&frames);
        assert!(
            hard_right_r > hard_right_l * 4,
            "left={hard_right_l} right={hard_right_r}"
        );
    }

    #[test]
    fn each_half_of_a_four_operator_pair_uses_its_own_pan() {
        let mut chip = Opal::boxed(OPL3_SAMPLE_RATE);
        chip.write_regs([
            (0x105, 0x01),
            (0x104, 0x01),
            (0x20, 0x21),
            (0x40, 0x3F),
            (0x60, 0xF0),
            (0x80, 0x0F),
            (0x23, 0x21),
            (0x43, 0x00),
            (0x63, 0xF0),
            (0x83, 0x0F),
            (0x28, 0x21),
            (0x48, 0x3F),
            (0x68, 0xF0),
            (0x88, 0x0F),
            (0x2B, 0x21),
            (0x4B, 0x00),
            (0x6B, 0xF0),
            (0x8B, 0x0F),
            (0xC0, 0x30),
            (0xC3, 0x31),
            (0xA0, 0x44),
            (0xB0, 0x32),
        ]);
        assert_eq!(chip.chan[0].out_source, [OP_NONE; 4]);
        assert_eq!(chip.chan[3].out_source, [3, 9, OP_NONE, OP_NONE]);

        let mut frames = [0i16; 4096];
        chip.pan(0, 0);
        chip.pan(3, 127);
        chip.render(&mut frames);
        let (split_l, split_r) = channel_energy(&frames);
        assert!(
            split_l > 1000 && split_r > 1000,
            "left={split_l} right={split_r}"
        );

        chip.pan(0, 0);
        chip.pan(3, 0);
        chip.render(&mut frames);
        let (both_left_l, both_left_r) = channel_energy(&frames);
        assert!(
            both_left_l > both_left_r * 4,
            "left={both_left_l} right={both_left_r}"
        );
    }

    #[test]
    fn slots_0_to_14_reach_the_left_output_one_sample_after_the_right() {
        let mut bank0 = Opal::boxed(OPL3_SAMPLE_RATE);
        let mut bank1 = Opal::boxed(OPL3_SAMPLE_RATE);
        bank0.write_regs(TEST_VOICE.iter().copied());
        bank1.write_regs(TEST_VOICE.iter().map(|&(reg, value)| (reg | 0x100, value)));

        let mut bank0_frames = [0i16; 4096];
        let mut bank1_frames = [0i16; 4096];
        bank0.render(&mut bank0_frames);
        bank1.render(&mut bank1_frames);
        let bank0_peak = bank0_frames
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        let bank1_peak = bank1_frames
            .iter()
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(bank0_peak > 1000, "bank0_peak was {bank0_peak}");
        assert!(bank1_peak > 1000, "bank1_peak was {bank1_peak}");

        for pair in bank0_frames.as_chunks::<2>().0.windows(2) {
            assert_eq!(pair[1][0], pair[0][1]);
        }
        for frame in bank1_frames.as_chunks::<2>().0 {
            assert_eq!(frame[0], frame[1]);
        }
    }

    #[test]
    fn pan_clamps_levels_above_127() {
        let mut chip = Opal::new(OPL3_SAMPLE_RATE);
        chip.pan(0, 127);
        let left = chip.chan[0].left_pan;
        let right = chip.chan[0].right_pan;
        assert!(left < right);

        chip.pan(0, 255);
        assert_eq!(chip.chan[0].left_pan, left);
        assert_eq!(chip.chan[0].right_pan, right);
    }

    #[test]
    fn render_stereo_matches_interleaved_render() {
        let mut a = Opal::boxed(OPL3_SAMPLE_RATE);
        let mut b = Opal::boxed(OPL3_SAMPLE_RATE);
        a.write_regs(TEST_VOICE.iter().copied());
        b.write_regs(TEST_VOICE.iter().copied());

        let mut interleaved = [0i16; 512];
        let mut stereo = [StereoSample::default(); 256];
        a.render(&mut interleaved);
        b.render_stereo(&mut stereo);

        for (i, frame) in stereo.iter().enumerate() {
            assert_eq!(frame.left, interleaved[i * 2]);
            assert_eq!(frame.right, interleaved[i * 2 + 1]);
        }
    }

    #[test]
    fn sample_rate_round_trips_as_u32() {
        let mut chip = Opal::new(48_000);
        assert_eq!(chip.sample_rate, 48_000);
        chip.set_sample_rate(44_100);
        assert_eq!(chip.sample_rate, 44_100);
    }

    #[test]
    fn sample_rate_zero_uses_native_opl3_rate() {
        let chip = Opal::new(0);
        assert_eq!(chip.sample_rate, OPL3_SAMPLE_RATE as i32);
    }

    #[test]
    fn sample_rate_above_the_core_limit_clamps() {
        let limit = i32::MAX - OPL3_SAMPLE_RATE as i32;
        let mut chip = Opal::new(limit as u32);
        assert_eq!(chip.sample_rate, limit);

        chip.set_sample_rate(limit as u32 + 1);
        assert_eq!(chip.sample_rate, limit);

        chip = Opal::new(u32::MAX);
        assert_eq!(chip.sample_rate, limit);
    }
}
