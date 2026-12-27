//! The ZAP data segment — read and write.
//!
//! This is a line-for-line port of the canonical Go runtime
//! (`github.com/zap-proto/go` `zap.go` + `builder.go`). Every offset,
//! bound check and growth rule is deliberately identical, because the
//! two runtimes must emit byte-identical buffers and must AGREE on
//! accept/reject for every input — honest and adversarial. The proof
//! lives in `tests/crosswire.rs`, which pins Go's actual output.
//!
//! Layout: fixed-size fields sit at compile-time offsets inside a
//! struct's fixed section; variable-length fields (`bytes` / `text`)
//! occupy an `(offset: u32, length: u32)` pair at their slot, where
//! `offset` is RELATIVE to the position of the offset cell itself.

use crate::wire::{WireError, HEADER_SIZE, MAGIC, VERSION, VERSION2};

/// Data-segment alignment, in bytes.
pub const ALIGNMENT: usize = 8;

// ── read side ───────────────────────────────────────────────────────

/// A parsed ZAP message: a validated byte buffer read with zero copies.
#[derive(Debug, Clone, Copy)]
pub struct Message<'a> {
    data: &'a [u8],
}

impl<'a> Message<'a> {
    /// Parse a ZAP message. Accepts both wire versions (v1 and v2 share
    /// one data-segment encoding); callers that require a specific
    /// generation gate on [`Message::version`] afterwards.
    ///
    /// The declared size must be at least the header — a `size = 0`
    /// buffer would otherwise pass and then index an empty slice.
    #[inline]
    pub fn parse(data: &'a [u8]) -> Result<Self, WireError> {
        let Some(hdr): Option<&[u8; HEADER_SIZE]> =
            data.get(..HEADER_SIZE).and_then(|s| s.try_into().ok())
        else {
            return Err(WireError::ShortHeader {
                want: HEADER_SIZE,
                got: data.len(),
            });
        };
        if hdr[0..4] != MAGIC {
            return Err(WireError::InvalidMagic);
        }
        let version = u16::from_le_bytes([hdr[4], hdr[5]]);
        if version != VERSION && version != VERSION2 {
            return Err(WireError::InvalidVersion(version));
        }
        let size = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]) as usize;
        if size < HEADER_SIZE || size > data.len() {
            return Err(WireError::ShortBody {
                want: size,
                got: data.len(),
            });
        }
        Ok(Message {
            data: &data[..size],
        })
    }

    /// The wire version byte (1 or 2).
    #[inline]
    pub fn version(&self) -> u16 {
        u16::from_le_bytes([self.data[4], self.data[5]])
    }

    /// The header flags word. The high byte carries the transport
    /// msgType (see [`crate::rpc::MSG_TYPE_ROUTER_BASE`]).
    #[inline]
    pub fn flags(&self) -> u16 {
        u16::from_le_bytes([self.data[6], self.data[7]])
    }

    /// Total message size, header included.
    #[inline]
    pub fn size(&self) -> usize {
        self.data.len()
    }

    /// The whole validated buffer.
    #[inline]
    pub fn bytes(&self) -> &'a [u8] {
        self.data
    }

    /// The root object.
    #[inline]
    pub fn root(&self) -> Object<'a> {
        let offset = u32::from_le_bytes([self.data[8], self.data[9], self.data[10], self.data[11]]);
        Object {
            data: self.data,
            offset: offset as usize,
        }
    }
}

/// A zero-copy view into one ZAP struct.
#[derive(Debug, Clone, Copy, Default)]
pub struct Object<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> Object<'a> {
    /// Absolute position of this object inside the message buffer.
    #[inline]
    pub fn offset(&self) -> usize {
        self.offset
    }

    /// True for the null object (offset 0 / unset pointer).
    #[inline]
    pub fn is_null(&self) -> bool {
        self.offset == 0 || self.data.is_empty()
    }

    #[inline]
    pub fn bool(&self, field: usize) -> bool {
        self.u8(field) != 0
    }

    #[inline]
    pub fn u8(&self, field: usize) -> u8 {
        self.offset
            .checked_add(field)
            .and_then(|pos| self.data.get(pos))
            .copied()
            .unwrap_or(0)
    }

    #[inline]
    pub fn u16(&self, field: usize) -> u16 {
        let Some(pos) = self.offset.checked_add(field) else {
            return 0;
        };
        let Some(b) = self.data.get(pos..pos + 2) else {
            return 0;
        };
        u16::from_le_bytes([b[0], b[1]])
    }

    #[inline]
    pub fn u32(&self, field: usize) -> u32 {
        let Some(pos) = self.offset.checked_add(field) else {
            return 0;
        };
        let Some(b) = self.data.get(pos..pos + 4) else {
            return 0;
        };
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    }

    #[inline]
    pub fn u64(&self, field: usize) -> u64 {
        let Some(pos) = self.offset.checked_add(field) else {
            return 0;
        };
        let Some(b) = self.data.get(pos..pos + 8) else {
            return 0;
        };
        u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
    }

    #[inline]
    pub fn i8(&self, field: usize) -> i8 {
        self.u8(field) as i8
    }
    #[inline]
    pub fn i16(&self, field: usize) -> i16 {
        self.u16(field) as i16
    }
    #[inline]
    pub fn i32(&self, field: usize) -> i32 {
        self.u32(field) as i32
    }
    #[inline]
    pub fn i64(&self, field: usize) -> i64 {
        self.u64(field) as i64
    }
    #[inline]
    pub fn f32(&self, field: usize) -> f32 {
        f32::from_bits(self.u32(field))
    }
    #[inline]
    pub fn f64(&self, field: usize) -> f64 {
        f64::from_bits(self.u64(field))
    }

    /// UTF-8 text at `field`. Invalid UTF-8 reads as empty rather than
    /// panicking — a hostile peer must never crash a reader.
    #[inline]
    pub fn text(&self, field: usize) -> &'a str {
        std::str::from_utf8(self.bytes(field)).unwrap_or("")
    }

    /// Bytes at `field`, aliasing the message buffer.
    ///
    /// The relative offset is an UNSIGNED FORWARD pointer. A crafted
    /// negative bit-pattern flows through as a huge positive value and
    /// is rejected by the bounds check; a target inside the wire header
    /// is rejected outright, since a payload can never legitimately
    /// live at offsets `0..HEADER_SIZE`. Without that rule a backward
    /// pointer could alias the header and leak the version/flags words.
    #[inline]
    pub fn bytes(&self, field: usize) -> &'a [u8] {
        let Some(pos) = self.offset.checked_add(field) else {
            return &[];
        };
        let Some(slot) = self.data.get(pos..pos + 8) else {
            return &[];
        };
        let rel = u32::from_le_bytes([slot[0], slot[1], slot[2], slot[3]]) as usize;
        if rel == 0 {
            return &[];
        }
        let len = u32::from_le_bytes([slot[4], slot[5], slot[6], slot[7]]) as usize;
        let abs = pos.saturating_add(rel);
        if abs < HEADER_SIZE {
            return &[];
        }
        let Some(end) = abs.checked_add(len) else {
            return &[];
        };
        self.data.get(abs..end).unwrap_or(&[])
    }

    /// A nested object at `field`.
    ///
    /// Here the relative offset is SIGNED: a builder may finalize a
    /// nested object before its parent, leaving the payload earlier in
    /// the segment. Any absolute target inside the wire header is still
    /// rejected.
    #[inline]
    pub fn object(&self, field: usize) -> Object<'a> {
        let Some(pos) = self.offset.checked_add(field) else {
            return Object::default();
        };
        let Some(slot) = self.data.get(pos..pos + 4) else {
            return Object::default();
        };
        let rel = u32::from_le_bytes([slot[0], slot[1], slot[2], slot[3]]) as i32;
        if rel == 0 {
            return Object::default();
        }
        let abs = pos as i64 + rel as i64;
        if abs < HEADER_SIZE as i64 || abs >= self.data.len() as i64 {
            return Object::default();
        }
        Object {
            data: self.data,
            offset: abs as usize,
        }
    }

    /// A list at `field`.
    ///
    /// The length is clamped to the message size: an attacker-set
    /// `length = 0xFFFFFFFF` would otherwise let a `for i in 0..len`
    /// consumer spin 4G times even though every element accessor
    /// returns zero.
    #[inline]
    pub fn list(&self, field: usize) -> List<'a> {
        let Some(pos) = self.offset.checked_add(field) else {
            return List::default();
        };
        let Some(slot) = self.data.get(pos..pos + 8) else {
            return List::default();
        };
        let rel = u32::from_le_bytes([slot[0], slot[1], slot[2], slot[3]]) as i32;
        if rel == 0 {
            return List::default();
        }
        let len = u32::from_le_bytes([slot[4], slot[5], slot[6], slot[7]]) as usize;
        if len > self.data.len() {
            return List::default();
        }
        let abs = pos as i64 + rel as i64;
        if abs < HEADER_SIZE as i64 || abs >= self.data.len() as i64 {
            return List::default();
        }
        List {
            data: self.data,
            offset: abs as usize,
            length: len,
        }
    }
}

/// A zero-copy view into one ZAP list.
#[derive(Debug, Clone, Copy, Default)]
pub struct List<'a> {
    data: &'a [u8],
    offset: usize,
    length: usize,
}

impl<'a> List<'a> {
    #[inline]
    pub fn len(&self) -> usize {
        self.length
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.length == 0
    }
    #[inline]
    pub fn is_null(&self) -> bool {
        self.data.is_empty()
    }

    #[inline]
    pub fn u8(&self, i: usize) -> u8 {
        if i >= self.length {
            return 0;
        }
        self.offset
            .checked_add(i)
            .and_then(|pos| self.data.get(pos))
            .copied()
            .unwrap_or(0)
    }

    #[inline]
    pub fn u32(&self, i: usize) -> u32 {
        if i >= self.length {
            return 0;
        }
        let Some(pos) = i.checked_mul(4).and_then(|o| self.offset.checked_add(o)) else {
            return 0;
        };
        let Some(b) = self.data.get(pos..pos + 4) else {
            return 0;
        };
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    }

    #[inline]
    pub fn u64(&self, i: usize) -> u64 {
        if i >= self.length {
            return 0;
        }
        let Some(pos) = i.checked_mul(8).and_then(|o| self.offset.checked_add(o)) else {
            return 0;
        };
        let Some(b) = self.data.get(pos..pos + 8) else {
            return 0;
        };
        u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
    }

    /// Element `i` of a struct list with the given stride.
    #[inline]
    pub fn object(&self, i: usize, elem_size: usize) -> Object<'a> {
        if i >= self.length {
            return Object::default();
        }
        Object {
            data: self.data,
            offset: self.offset + i * elem_size,
        }
    }

    /// The list's raw bytes (byte lists).
    #[inline]
    pub fn bytes(&self) -> &'a [u8] {
        if self.data.is_empty() {
            return &[];
        }
        let Some(end) = self.offset.checked_add(self.length) else {
            return &[];
        };
        self.data.get(self.offset..end).unwrap_or(&[])
    }
}

// ── write side ──────────────────────────────────────────────────────

/// Builds a ZAP message: a growable buffer whose `buf.len()` is the
/// high-water mark. The 16-byte header is reserved up front and
/// patched by [`Builder::finish`].
#[derive(Debug)]
pub struct Builder {
    buf: Vec<u8>,
    root_offset: usize,
}

impl Builder {
    /// A builder emitting a v1 header — the baseline this runtime uses
    /// for plain messages.
    #[inline]
    pub fn new(capacity: usize) -> Self {
        Self::with_version(capacity, VERSION)
    }

    /// A builder emitting a v2 header — what the RPC call envelope and
    /// the transport framing use, so the bytes match the other language
    /// runtimes exactly.
    #[inline]
    pub fn v2(capacity: usize) -> Self {
        Self::with_version(capacity, VERSION2)
    }

    #[inline]
    fn with_version(capacity: usize, version: u16) -> Self {
        let cap = if capacity < HEADER_SIZE {
            256
        } else {
            capacity
        };
        let mut buf = Vec::with_capacity(cap);
        let mut hdr = [0u8; HEADER_SIZE];
        hdr[0..4].copy_from_slice(&MAGIC);
        hdr[4..6].copy_from_slice(&version.to_le_bytes());
        buf.extend_from_slice(&hdr);
        Builder {
            buf,
            root_offset: 0,
        }
    }

    /// Reset for reuse; the header magic and version stay.
    #[inline]
    pub fn reset(&mut self) {
        self.buf.truncate(HEADER_SIZE);
        self.buf[6..HEADER_SIZE].fill(0);
        self.root_offset = 0;
    }

    #[inline]
    fn align(&mut self, alignment: usize) {
        debug_assert!(alignment.is_power_of_two());
        let rem = self.buf.len() & (alignment - 1);
        if rem != 0 {
            self.buf.resize(self.buf.len() + (alignment - rem), 0);
        }
    }

    /// Start an object with the given fixed-section size.
    ///
    /// The fixed section is reserved and zero-filled up front, so
    /// fields may be set in any order and any variable tail written
    /// afterwards lands AFTER the whole fixed section — never
    /// interleaved with a field that has not been written yet.
    #[inline]
    pub fn object(&mut self, data_size: usize) -> ObjectBuilder<'_> {
        self.align(ALIGNMENT);
        let start = self.buf.len();
        self.buf.resize(start + data_size, 0);
        ObjectBuilder {
            b: self,
            start,
            fixed_end: data_size,
            var_fields_inline: [0; 8],
            var_fields_len: 0,
            var_fields_extra: None,
        }
    }

    /// Append raw bytes at an aligned position; returns their offset.
    #[inline]
    pub fn write_bytes(&mut self, data: &[u8]) -> usize {
        if data.is_empty() {
            return 0;
        }
        self.align(ALIGNMENT);
        let offset = self.buf.len();
        self.buf.extend_from_slice(data);
        offset
    }

    /// Append a string; returns its offset.
    #[inline]
    pub fn write_text(&mut self, s: &str) -> usize {
        self.write_bytes(s.as_bytes())
    }

    /// Start a list with the given element stride.
    #[inline]
    pub fn list(&mut self, elem_size: usize) -> ListBuilder<'_> {
        self.align(ALIGNMENT);
        let start = self.buf.len();
        ListBuilder {
            b: self,
            start,
            elem_size,
            count: 0,
        }
    }

    /// Finalize: patch root offset + size and return the message.
    #[inline]
    pub fn finish(mut self) -> Vec<u8> {
        let root = self.root_offset as u32;
        let size = self.buf.len() as u32;
        self.buf[8..12].copy_from_slice(&root.to_le_bytes());
        self.buf[12..16].copy_from_slice(&size.to_le_bytes());
        self.buf
    }

    /// Finalize with the header flags word set.
    #[inline]
    pub fn finish_with_flags(mut self, flags: u16) -> Vec<u8> {
        self.buf[6..8].copy_from_slice(&flags.to_le_bytes());
        self.finish()
    }
}

/// Builds one struct inside a [`Builder`].
#[derive(Debug)]
pub struct ObjectBuilder<'b> {
    b: &'b mut Builder,
    start: usize,
    fixed_end: usize,
    var_fields_inline: [u16; 8],
    var_fields_len: u8,
    var_fields_extra: Option<Vec<usize>>,
}

impl ObjectBuilder<'_> {
    #[inline]
    fn ensure(&mut self, end: usize) {
        if end > self.fixed_end {
            self.extend_fixed(end);
        }
    }

    #[cold]
    fn extend_fixed(&mut self, end: usize) {
        let delta = end - self.fixed_end;
        let tail_start = self.start + self.fixed_end;
        let cur_len = self.b.buf.len();
        if tail_start == cur_len {
            self.b.buf.resize(self.start + end, 0);
        } else {
            // Rare fallback: a caller wrote beyond the declared `data_size`
            // after variable fields were already appended. Shift the tail
            // right by `delta` and bump each recorded relative offset so
            // the wire bytes stay identical to deferred flushing.
            self.b.buf.resize(cur_len + delta, 0);
            self.b
                .buf
                .copy_within(tail_start..cur_len, tail_start + delta);
            self.b.buf[tail_start..tail_start + delta].fill(0);
            let inline_len = self.var_fields_len as usize;
            for i in 0..inline_len {
                let field = self.var_fields_inline[i] as usize;
                let p = self.start + field;
                let rel = i32::from_le_bytes(self.b.buf[p..p + 4].try_into().unwrap());
                if rel != 0 {
                    let new_rel = rel + delta as i32;
                    self.b.buf[p..p + 4].copy_from_slice(&new_rel.to_le_bytes());
                }
            }
            if let Some(extra) = &self.var_fields_extra {
                for &field in extra {
                    let p = self.start + field;
                    let rel = i32::from_le_bytes(self.b.buf[p..p + 4].try_into().unwrap());
                    if rel != 0 {
                        let new_rel = rel + delta as i32;
                        self.b.buf[p..p + 4].copy_from_slice(&new_rel.to_le_bytes());
                    }
                }
            }
        }
        self.fixed_end = end;
    }

    #[inline]
    fn record_var_field(&mut self, field: usize) {
        let len = self.var_fields_len as usize;
        if let Ok(f16) = u16::try_from(field) {
            if self.var_fields_inline[..len].contains(&f16) {
                return;
            }
            if len < self.var_fields_inline.len() {
                self.var_fields_inline[len] = f16;
                self.var_fields_len = (len + 1) as u8;
                return;
            }
        }
        let extra = self.var_fields_extra.get_or_insert_with(Vec::new);
        if !extra.contains(&field) {
            extra.push(field);
        }
    }

    #[inline]
    pub fn set_bool(&mut self, field: usize, v: bool) {
        self.set_u8(field, u8::from(v));
    }

    #[inline]
    pub fn set_u8(&mut self, field: usize, v: u8) {
        self.ensure(field + 1);
        self.b.buf[self.start + field] = v;
    }

    #[inline]
    pub fn set_u16(&mut self, field: usize, v: u16) {
        self.ensure(field + 2);
        let p = self.start + field;
        self.b.buf[p..p + 2].copy_from_slice(&v.to_le_bytes());
    }

    #[inline]
    pub fn set_u32(&mut self, field: usize, v: u32) {
        self.ensure(field + 4);
        let p = self.start + field;
        self.b.buf[p..p + 4].copy_from_slice(&v.to_le_bytes());
    }

    #[inline]
    pub fn set_u64(&mut self, field: usize, v: u64) {
        self.ensure(field + 8);
        let p = self.start + field;
        self.b.buf[p..p + 8].copy_from_slice(&v.to_le_bytes());
    }

    #[inline]
    pub fn set_i8(&mut self, field: usize, v: i8) {
        self.set_u8(field, v as u8);
    }
    #[inline]
    pub fn set_i16(&mut self, field: usize, v: i16) {
        self.set_u16(field, v as u16);
    }
    #[inline]
    pub fn set_i32(&mut self, field: usize, v: i32) {
        self.set_u32(field, v as u32);
    }
    #[inline]
    pub fn set_i64(&mut self, field: usize, v: i64) {
        self.set_u64(field, v as u64);
    }
    #[inline]
    pub fn set_f32(&mut self, field: usize, v: f32) {
        self.set_u32(field, v.to_bits());
    }
    #[inline]
    pub fn set_f64(&mut self, field: usize, v: f64) {
        self.set_u64(field, v.to_bits());
    }

    #[inline]
    pub fn set_text(&mut self, field: usize, v: &str) {
        self.set_bytes(field, v.as_bytes());
    }

    /// Set a bytes field. Appends the payload directly after the fixed
    /// section with zero intermediate copies or heap allocations, and
    /// writes `(rel_offset, length)` into the field slot.
    #[inline]
    pub fn set_bytes(&mut self, field: usize, v: &[u8]) {
        self.ensure(field + 8);
        let p = self.start + field;
        if v.is_empty() {
            self.b.buf[p..p + 8].fill(0);
            return;
        }
        let data_pos = self.b.buf.len();
        self.b.buf.extend_from_slice(v);
        let rel = (data_pos as i64 - p as i64) as i32;
        self.b.buf[p..p + 4].copy_from_slice(&rel.to_le_bytes());
        self.b.buf[p + 4..p + 8].copy_from_slice(&(v.len() as u32).to_le_bytes());
        self.record_var_field(field);
    }

    /// Point `field` at an already-built nested object.
    #[inline]
    pub fn set_object(&mut self, field: usize, obj_offset: usize) {
        self.ensure(field + 4);
        let p = self.start + field;
        if obj_offset == 0 {
            self.b.buf[p..p + 4].fill(0);
            return;
        }
        let rel = (obj_offset as i64 - p as i64) as i32;
        self.b.buf[p..p + 4].copy_from_slice(&rel.to_le_bytes());
    }

    /// Point `field` at an already-built list.
    #[inline]
    pub fn set_list(&mut self, field: usize, list_offset: usize, length: usize) {
        self.ensure(field + 8);
        let p = self.start + field;
        if list_offset == 0 || length == 0 {
            self.b.buf[p..p + 8].fill(0);
            return;
        }
        let rel = (list_offset as i64 - p as i64) as i32;
        self.b.buf[p..p + 4].copy_from_slice(&rel.to_le_bytes());
        self.b.buf[p + 4..p + 8].copy_from_slice(&(length as u32).to_le_bytes());
    }

    /// Finalize this object and return its offset within the message.
    #[inline]
    pub fn finish(self) -> usize {
        self.start
    }

    /// [`ObjectBuilder::finish`], and make this object the message root.
    #[inline]
    pub fn finish_as_root(self) -> usize {
        self.b.root_offset = self.start;
        self.start
    }
}

/// Builds one list inside a [`Builder`].
#[derive(Debug)]
pub struct ListBuilder<'b> {
    b: &'b mut Builder,
    start: usize,
    elem_size: usize,
    count: usize,
}

impl ListBuilder<'_> {
    #[inline]
    pub fn elem_size(&self) -> usize {
        self.elem_size
    }

    #[inline]
    pub fn add_u8(&mut self, v: u8) {
        self.b.buf.push(v);
        self.count += 1;
    }

    #[inline]
    pub fn add_u32(&mut self, v: u32) {
        self.b.buf.extend_from_slice(&v.to_le_bytes());
        self.count += 1;
    }

    #[inline]
    pub fn add_u64(&mut self, v: u64) {
        self.b.buf.extend_from_slice(&v.to_le_bytes());
        self.count += 1;
    }

    /// Append raw bytes (byte lists); each byte counts as an element.
    #[inline]
    pub fn add_bytes(&mut self, data: &[u8]) {
        self.b.buf.extend_from_slice(data);
        self.count += data.len();
    }

    /// Returns `(offset, length)` for [`ObjectBuilder::set_list`].
    #[inline]
    pub fn finish(self) -> (usize, usize) {
        (self.start, self.count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_roundtrip() {
        let mut b = Builder::new(64);
        {
            let mut ob = b.object(24);
            ob.set_u32(0, 0xdead_beef);
            ob.set_u64(8, 42);
            ob.set_text(16, "hanzo");
            ob.finish_as_root();
        }
        let bytes = b.finish();

        let m = Message::parse(&bytes).unwrap();
        let r = m.root();
        assert_eq!(r.u32(0), 0xdead_beef);
        assert_eq!(r.u64(8), 42);
        assert_eq!(r.text(16), "hanzo");
        assert_eq!(m.version(), VERSION);
    }

    #[test]
    fn empty_bytes_is_a_null_pointer() {
        let mut b = Builder::new(64);
        {
            let mut ob = b.object(8);
            ob.set_bytes(0, b"");
            ob.finish_as_root();
        }
        let bytes = b.finish();
        assert_eq!(bytes.len(), HEADER_SIZE + 8);
        let m = Message::parse(&bytes).unwrap();
        assert!(m.root().bytes(0).is_empty());
    }

    #[test]
    fn list_roundtrip() {
        let mut b = Builder::new(64);
        let (off, len) = {
            let mut lb = b.list(4);
            lb.add_u32(1);
            lb.add_u32(2);
            lb.add_u32(3);
            lb.finish()
        };
        {
            let mut ob = b.object(8);
            ob.set_list(0, off, len);
            ob.finish_as_root();
        }
        let bytes = b.finish();
        let m = Message::parse(&bytes).unwrap();
        let l = m.root().list(0);
        assert_eq!(l.len(), 3);
        assert_eq!((l.u32(0), l.u32(1), l.u32(2)), (1, 2, 3));
    }

    /// A crafted backward pointer must not be able to alias the wire
    /// header and leak the version/flags words.
    #[test]
    fn rejects_backward_bytes_pointer() {
        let mut b = Builder::new(64);
        {
            let mut ob = b.object(8);
            ob.set_bytes(0, b"payload");
            ob.finish_as_root();
        }
        let mut bytes = b.finish();
        // Field cell sits at HEADER_SIZE; point it back at offset 0.
        let rel = -(HEADER_SIZE as i32);
        bytes[HEADER_SIZE..HEADER_SIZE + 4].copy_from_slice(&rel.to_le_bytes());
        let m = Message::parse(&bytes).unwrap();
        assert!(
            m.root().bytes(0).is_empty(),
            "header must not be readable as payload"
        );
    }

    /// length = 0xFFFFFFFF must not survive into a consumer loop.
    #[test]
    fn clamps_absurd_list_length() {
        let mut b = Builder::new(64);
        let (off, len) = {
            let mut lb = b.list(4);
            lb.add_u32(7);
            lb.finish()
        };
        {
            let mut ob = b.object(8);
            ob.set_list(0, off, len);
            ob.finish_as_root();
        }
        let mut bytes = b.finish();
        // The list elements were laid down first, so the root object does
        // NOT start at HEADER_SIZE — ask the message where it is rather
        // than assuming, or the patch lands on the wrong cell and the
        // test passes without exercising the clamp at all.
        let root = Message::parse(&bytes).unwrap().root().offset();
        bytes[root + 4..root + 8].copy_from_slice(&u32::MAX.to_le_bytes());
        let m = Message::parse(&bytes).unwrap();
        assert_eq!(m.root().list(0).len(), 0);
    }

    #[test]
    fn rejects_size_smaller_than_header() {
        let mut bytes = vec![0u8; 32];
        bytes[0..4].copy_from_slice(&MAGIC);
        bytes[4..6].copy_from_slice(&VERSION.to_le_bytes());
        // size = 0
        assert!(Message::parse(&bytes).is_err());
    }

    #[test]
    fn under_declared_data_size_shifts_tail_and_patches_offsets() {
        let mut b = Builder::new(64);
        {
            // Declare only 8 bytes, write bytes at 0, then extend fixed section to 16.
            let mut ob = b.object(8);
            ob.set_bytes(0, b"hello");
            ob.set_u32(12, 0x1234_5678);
            ob.finish_as_root();
        }
        let bytes = b.finish();
        let m = Message::parse(&bytes).unwrap();
        let r = m.root();
        assert_eq!(r.bytes(0), b"hello");
        assert_eq!(r.u32(12), 0x1234_5678);
    }

    #[test]
    fn builder_reset_reuses_buffer_cleanly() {
        let mut b = Builder::new(64);
        {
            let mut ob = b.object(16);
            ob.set_u32(0, 1);
            ob.set_bytes(8, b"first");
            ob.finish_as_root();
        }
        b.reset();
        {
            let mut ob = b.object(16);
            ob.set_u32(0, 2);
            ob.set_bytes(8, b"second");
            ob.finish_as_root();
        }
        let bytes = b.finish();
        let m = Message::parse(&bytes).unwrap();
        assert_eq!(m.flags(), 0);
        assert_eq!(m.root().u32(0), 2);
        assert_eq!(m.root().bytes(8), b"second");
    }
}
