//! Compact, self-describing binary `serde` codec (`PLB1`) and fast 128-bit
//! integrity hash for disk layer caches and engine-to-rule-host snapshots.
//!
//! Struct field names and enum variant names are interned inline into a
//! stream-local dictionary so repeated keys cost a single byte on the wire and
//! decode as zero-copy slices into the input buffer. The wire format is
//! self-describing so `#[serde(default)]`, `#[serde(skip_serializing_if)]`,
//! `#[serde(flatten)]`, and `serde_json::Value` round-trip identically to JSON.

use std::fmt;

use foldhash::HashMap;
use serde::de::{
    self, Deserialize, DeserializeSeed, EnumAccess, MapAccess, SeqAccess, VariantAccess, Visitor,
};
use serde::ser::{
    self, Serialize, SerializeMap, SerializeSeq, SerializeStruct, SerializeStructVariant,
    SerializeTuple, SerializeTupleStruct, SerializeTupleVariant,
};

const MAGIC: [u8; 4] = *b"PLB1";
const FAST_MAGIC: [u8; 4] = *b"PLF1";
const MAX_DEPTH: usize = 128;

const TAG_END: u8 = 0x00;
const TAG_UNIT: u8 = 0x01;
const TAG_NONE: u8 = 0x02;
const TAG_SOME: u8 = 0x03;
const TAG_FALSE: u8 = 0x04;
const TAG_TRUE: u8 = 0x05;
const TAG_UINT: u8 = 0x06;
const TAG_INT: u8 = 0x07;
const TAG_U128: u8 = 0x08;
const TAG_I128: u8 = 0x09;
const TAG_F32: u8 = 0x0A;
const TAG_F64: u8 = 0x0B;
const TAG_CHAR: u8 = 0x0C;
const TAG_STR: u8 = 0x0D;
const TAG_BYTES: u8 = 0x0E;
const TAG_SEQ: u8 = 0x0F;
const TAG_SEQ_UNBOUNDED: u8 = 0x10;
const TAG_MAP: u8 = 0x11;
const TAG_MAP_UNBOUNDED: u8 = 0x12;
const TAG_STRUCT: u8 = 0x13;
const TAG_UNIT_VARIANT: u8 = 0x14;
const TAG_NEWTYPE_VARIANT: u8 = 0x15;
const TAG_TUPLE_VARIANT: u8 = 0x16;
const TAG_STRUCT_VARIANT: u8 = 0x17;
const TAG_SMALL_UINT_MASK: u8 = 0x80;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CodecError(String);

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CodecError {}

impl ser::Error for CodecError {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Self(msg.to_string())
    }
}

impl de::Error for CodecError {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Self(msg.to_string())
    }
}

pub(crate) type Result<T> = std::result::Result<T, CodecError>;

pub(crate) fn to_vec<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>> {
    to_vec_with_capacity(value, 256)
}

pub(crate) fn to_vec_with_capacity<T: Serialize + ?Sized>(
    value: &T,
    capacity: usize,
) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(capacity.max(MAGIC.len()));
    out.extend_from_slice(&MAGIC);
    let mut ser = BinarySerializer {
        out,
        syms: HashMap::default(),
    };
    value.serialize(&mut ser)?;
    Ok(ser.out)
}

#[inline(never)]
pub(crate) fn from_slice<'de, T: Deserialize<'de>>(bytes: &'de [u8]) -> Result<T> {
    if bytes.len() < MAGIC.len() || bytes[..MAGIC.len()] != MAGIC {
        return Err(CodecError("invalid PLB1 magic header".to_string()));
    }
    let mut de = BinaryDeserializer {
        input: bytes,
        pos: MAGIC.len(),
        syms: Vec::new(),
        depth: 0,
    };
    let value = T::deserialize(&mut de)?;
    if de.pos != de.input.len() {
        return Err(CodecError(
            "trailing bytes after PLB1 root value".to_string(),
        ));
    }
    Ok(value)
}

/// Positional binary encoder (`PLF1`) for fixed-schema snapshot slices that
/// omit `#[serde(flatten)]` and `#[serde(skip_serializing_if)]`. Avoids
/// per-struct field-name tags and symbol-table hashing on large fact vectors.
#[cfg(any(feature = "engine", test))]
pub(crate) fn fast_to_vec_with_capacity<T: Serialize + ?Sized>(
    value: &T,
    capacity: usize,
) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(capacity.max(FAST_MAGIC.len()));
    out.extend_from_slice(&FAST_MAGIC);
    let mut ser = FastSerializer { out };
    value.serialize(&mut ser)?;
    Ok(ser.out)
}

/// Decodes a `PLF1` positional binary payload produced by
/// [`fast_to_vec_with_capacity`].
// The language frontends are the engine-side users of these.
#[cfg_attr(
    all(
        feature = "engine",
        not(any(feature = "lang-go", feature = "lang-typescript"))
    ),
    allow(dead_code)
)]
#[inline(never)]
pub(crate) fn fast_from_slice<'de, T: Deserialize<'de>>(bytes: &'de [u8]) -> Result<T> {
    if bytes.len() < FAST_MAGIC.len() || bytes[..FAST_MAGIC.len()] != FAST_MAGIC {
        return Err(CodecError("invalid PLF1 magic header".to_string()));
    }
    let mut de = FastDeserializer {
        input: bytes,
        pos: FAST_MAGIC.len(),
        depth: 0,
    };
    let value = T::deserialize(&mut de)?;
    if de.pos != de.input.len() {
        return Err(CodecError(
            "trailing bytes after PLF1 root value".to_string(),
        ));
    }
    Ok(value)
}

// The language frontends are the engine-side users of these.
#[cfg_attr(
    all(
        feature = "engine",
        not(any(feature = "lang-go", feature = "lang-typescript"))
    ),
    allow(dead_code)
)]
#[cfg(feature = "engine")]
const CHUNKED_FAST_MAGIC: [u8; 4] = *b"PLFC";
// The language frontends are the engine-side users of these.
#[cfg_attr(
    all(
        feature = "engine",
        not(any(feature = "lang-go", feature = "lang-typescript"))
    ),
    allow(dead_code)
)]
#[cfg(feature = "engine")]
const CHUNKED_FAST_CHUNKS: usize = 8;

/// Encodes a `PLB1` header and a slice of items partitioned into a deterministic
/// number of `PLF1` chunks (`PLFC` container). Large slices encode in parallel
/// across `rayon` workers with deterministic bytes independent of thread count.
// The language frontends are the engine-side users of these.
#[cfg_attr(
    all(
        feature = "engine",
        not(any(feature = "lang-go", feature = "lang-typescript"))
    ),
    allow(dead_code)
)]
#[cfg(feature = "engine")]
pub(crate) fn encode_chunked_fast_with<H, T, F>(
    header: &H,
    items: &[T],
    encode_chunk: F,
) -> Result<Vec<u8>>
where
    H: Serialize + ?Sized,
    T: Sync,
    F: Fn(&[T]) -> Result<Vec<u8>> + Sync,
{
    use rayon::prelude::*;

    let header_bytes = to_vec(header)?;
    let header_len = u32::try_from(header_bytes.len())
        .map_err(|_| CodecError("PLFC header exceeds u32 length".to_string()))?;

    let chunk_slices: Vec<&[T]> = if items.len() >= 64 {
        let chunk_size = items.len().div_ceil(CHUNKED_FAST_CHUNKS);
        items.chunks(chunk_size).collect()
    } else if items.is_empty() {
        Vec::new()
    } else {
        vec![items]
    };

    let encoded_chunks: Vec<Vec<u8>> = if chunk_slices.len() > 1 {
        chunk_slices
            .par_iter()
            .map(|chunk| encode_chunk(chunk))
            .collect::<Result<Vec<_>>>()?
    } else {
        chunk_slices
            .iter()
            .map(|chunk| encode_chunk(chunk))
            .collect::<Result<Vec<_>>>()?
    };

    let chunk_count = u32::try_from(encoded_chunks.len())
        .map_err(|_| CodecError("PLFC chunk count exceeds u32".to_string()))?;
    let total_payload: usize = encoded_chunks.iter().map(Vec::len).sum();
    let total_size = CHUNKED_FAST_MAGIC.len()
        + 4
        + header_bytes.len()
        + 4
        + encoded_chunks.len() * 4
        + total_payload;
    let mut out = Vec::with_capacity(total_size);
    out.extend_from_slice(&CHUNKED_FAST_MAGIC);
    out.extend_from_slice(&header_len.to_le_bytes());
    out.extend_from_slice(&header_bytes);
    out.extend_from_slice(&chunk_count.to_le_bytes());
    for chunk in &encoded_chunks {
        let len = u32::try_from(chunk.len())
            .map_err(|_| CodecError("PLFC chunk exceeds u32 length".to_string()))?;
        out.extend_from_slice(&len.to_le_bytes());
    }
    for chunk in &encoded_chunks {
        out.extend_from_slice(chunk);
    }
    Ok(out)
}

/// Decodes a `PLFC` container produced by [`encode_chunked_fast_with`], decoding
/// `PLF1` chunks in parallel across `rayon` workers.
// The language frontends are the engine-side users of these.
#[cfg_attr(
    all(
        feature = "engine",
        not(any(feature = "lang-go", feature = "lang-typescript"))
    ),
    allow(dead_code)
)]
#[cfg(feature = "engine")]
pub(crate) fn decode_chunked_fast_with<H, T, F>(
    bytes: &[u8],
    decode_chunk: F,
) -> Result<(H, Vec<T>)>
where
    H: for<'de> Deserialize<'de>,
    T: Send,
    F: Fn(&[u8]) -> Result<Vec<T>> + Sync,
{
    use rayon::prelude::*;

    if bytes.len() < CHUNKED_FAST_MAGIC.len() + 8
        || bytes[..CHUNKED_FAST_MAGIC.len()] != CHUNKED_FAST_MAGIC
    {
        return Err(CodecError("invalid PLFC magic header".to_string()));
    }
    let mut pos = CHUNKED_FAST_MAGIC.len();
    let header_len = u32::from_le_bytes(
        bytes[pos..pos + 4]
            .try_into()
            .map_err(|_| CodecError("truncated PLFC header len".to_string()))?,
    ) as usize;
    pos += 4;
    let header_end = pos
        .checked_add(header_len)
        .filter(|&end| end <= bytes.len())
        .ok_or_else(|| CodecError("truncated PLFC header".to_string()))?;
    let header: H = from_slice(&bytes[pos..header_end])?;
    pos = header_end;

    let count_end = pos
        .checked_add(4)
        .filter(|&end| end <= bytes.len())
        .ok_or_else(|| CodecError("truncated PLFC chunk count".to_string()))?;
    let chunk_count = u32::from_le_bytes(
        bytes[pos..count_end]
            .try_into()
            .map_err(|_| CodecError("truncated PLFC chunk count".to_string()))?,
    ) as usize;
    pos = count_end;
    if chunk_count > 256 {
        return Err(CodecError("PLFC chunk count exceeds limit".to_string()));
    }

    let table_bytes = chunk_count
        .checked_mul(4)
        .and_then(|len| pos.checked_add(len))
        .filter(|&end| end <= bytes.len())
        .ok_or_else(|| CodecError("truncated PLFC chunk table".to_string()))?;
    let mut chunk_lens = Vec::with_capacity(chunk_count);
    while pos < table_bytes {
        let len = u32::from_le_bytes(
            bytes[pos..pos + 4]
                .try_into()
                .map_err(|_| CodecError("truncated PLFC chunk len".to_string()))?,
        ) as usize;
        chunk_lens.push(len);
        pos += 4;
    }

    let mut chunk_slices = Vec::with_capacity(chunk_count);
    for len in chunk_lens {
        let end = pos
            .checked_add(len)
            .filter(|&end| end <= bytes.len())
            .ok_or_else(|| CodecError("truncated PLFC chunk payload".to_string()))?;
        chunk_slices.push(&bytes[pos..end]);
        pos = end;
    }
    if pos != bytes.len() {
        return Err(CodecError(
            "trailing bytes after PLFC chunk payloads".to_string(),
        ));
    }

    let decoded_chunks: Vec<Vec<T>> = if chunk_slices.len() > 1 {
        chunk_slices
            .par_iter()
            .map(|slice| decode_chunk(slice))
            .collect::<Result<Vec<_>>>()?
    } else {
        chunk_slices
            .iter()
            .map(|slice| decode_chunk(slice))
            .collect::<Result<Vec<_>>>()?
    };

    let total_items: usize = decoded_chunks.iter().map(Vec::len).sum();
    let mut items = Vec::with_capacity(total_items);
    for chunk in decoded_chunks {
        items.extend(chunk);
    }
    Ok((header, items))
}

/// Fast deterministic 128-bit non-cryptographic integrity digest for cache
/// blobs. Processes 16 bytes per iteration using widening 64×64→128-bit
/// multiplication, then finalizes with splitmix64/wyhash mixing.
#[cfg(any(feature = "engine", test))]
pub(crate) fn fast_hash_128_hex(domain: &[u8], payload: &[u8]) -> String {
    const K0: u64 = 0xa076_1d64_78bd_642f;
    const K1: u64 = 0xe703_7ed1_a0b4_28db;
    const K2: u64 = 0x8ebc_6af0_9c88_c6e3;
    const K3: u64 = 0x5899_65cc_7537_4cc3;

    #[inline(always)]
    fn mix(a: u64, b: u64) -> u64 {
        let wide = u128::from(a).wrapping_mul(u128::from(b));
        (wide as u64) ^ ((wide >> 64) as u64)
    }

    #[inline(always)]
    fn fold_slice(mut h0: u64, mut h1: u64, bytes: &[u8]) -> (u64, u64) {
        let mut chunks = bytes.chunks_exact(16);
        for chunk in &mut chunks {
            let w0 = u64::from_le_bytes(chunk[..8].try_into().expect("8-byte chunk"));
            let w1 = u64::from_le_bytes(chunk[8..16].try_into().expect("8-byte chunk"));
            h0 = mix(h0 ^ w0, K0 ^ w1);
            h1 = mix(h1 ^ w1, K1 ^ w0);
        }
        let rem = chunks.remainder();
        let mut tail = [0u8; 16];
        tail[..rem.len()].copy_from_slice(rem);
        let t0 = u64::from_le_bytes(tail[..8].try_into().expect("8-byte tail"));
        let t1 = u64::from_le_bytes(tail[8..16].try_into().expect("8-byte tail"));
        let len = bytes.len() as u64;
        h0 = mix(h0 ^ t0 ^ len, K2);
        h1 = mix(h1 ^ t1 ^ len.rotate_left(32), K3);
        (h0, h1)
    }

    let (h0, h1) = fold_slice(
        K0 ^ (domain.len() as u64),
        K1 ^ (payload.len() as u64),
        domain,
    );
    let (h0, h1) = fold_slice(h0, h1, payload);
    let f0 = mix(h0 ^ K3, h1 ^ K0);
    let f1 = mix(h1 ^ K2, f0 ^ K1);
    format!("{f0:016x}{f1:016x}")
}

#[inline]
fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7F) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

#[inline]
fn zigzag_encode(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

#[inline]
fn zigzag_decode(value: u64) -> i64 {
    ((value >> 1) as i64) ^ (-((value & 1) as i64))
}

struct BinarySerializer {
    out: Vec<u8>,
    syms: HashMap<&'static str, u32>,
}

impl BinarySerializer {
    #[inline]
    fn write_len_bytes(&mut self, bytes: &[u8]) {
        write_varint(&mut self.out, bytes.len() as u64);
        self.out.extend_from_slice(bytes);
    }

    #[inline]
    fn write_uint(&mut self, value: u64) {
        if value < 128 {
            self.out.push(TAG_SMALL_UINT_MASK | (value as u8));
        } else {
            self.out.push(TAG_UINT);
            write_varint(&mut self.out, value);
        }
    }

    #[inline]
    fn write_variant_sym(&mut self, name: &'static str) {
        if let Some(&id) = self.syms.get(name) {
            write_varint(&mut self.out, u64::from(id) + 1);
        } else {
            let id = self.syms.len() as u32;
            self.syms.insert(name, id);
            self.out.push(0);
            self.write_len_bytes(name.as_bytes());
        }
    }

    #[inline]
    fn write_field_sym(&mut self, name: &'static str) {
        if let Some(&id) = self.syms.get(name) {
            write_varint(&mut self.out, u64::from(id) + 2);
        } else {
            let id = self.syms.len() as u32;
            self.syms.insert(name, id);
            self.out.push(1);
            self.write_len_bytes(name.as_bytes());
        }
    }
}

impl<'a> ser::Serializer for &'a mut BinarySerializer {
    type Ok = ();
    type Error = CodecError;
    type SerializeSeq = SeqEncoder<'a>;
    type SerializeTuple = TupleEncoder<'a>;
    type SerializeTupleStruct = TupleEncoder<'a>;
    type SerializeTupleVariant = TupleEncoder<'a>;
    type SerializeMap = MapEncoder<'a>;
    type SerializeStruct = StructEncoder<'a>;
    type SerializeStructVariant = StructEncoder<'a>;

    fn serialize_bool(self, v: bool) -> Result<()> {
        self.out.push(if v { TAG_TRUE } else { TAG_FALSE });
        Ok(())
    }

    fn serialize_i8(self, v: i8) -> Result<()> {
        self.serialize_i64(i64::from(v))
    }

    fn serialize_i16(self, v: i16) -> Result<()> {
        self.serialize_i64(i64::from(v))
    }

    fn serialize_i32(self, v: i32) -> Result<()> {
        self.serialize_i64(i64::from(v))
    }

    fn serialize_i64(self, v: i64) -> Result<()> {
        self.out.push(TAG_INT);
        write_varint(&mut self.out, zigzag_encode(v));
        Ok(())
    }

    fn serialize_i128(self, v: i128) -> Result<()> {
        self.out.push(TAG_I128);
        self.out.extend_from_slice(&v.to_le_bytes());
        Ok(())
    }

    fn serialize_u8(self, v: u8) -> Result<()> {
        self.write_uint(u64::from(v));
        Ok(())
    }

    fn serialize_u16(self, v: u16) -> Result<()> {
        self.write_uint(u64::from(v));
        Ok(())
    }

    fn serialize_u32(self, v: u32) -> Result<()> {
        self.write_uint(u64::from(v));
        Ok(())
    }

    fn serialize_u64(self, v: u64) -> Result<()> {
        self.write_uint(v);
        Ok(())
    }

    fn serialize_u128(self, v: u128) -> Result<()> {
        self.out.push(TAG_U128);
        self.out.extend_from_slice(&v.to_le_bytes());
        Ok(())
    }

    fn serialize_f32(self, v: f32) -> Result<()> {
        self.out.push(TAG_F32);
        self.out.extend_from_slice(&v.to_le_bytes());
        Ok(())
    }

    fn serialize_f64(self, v: f64) -> Result<()> {
        self.out.push(TAG_F64);
        self.out.extend_from_slice(&v.to_le_bytes());
        Ok(())
    }

    fn serialize_char(self, v: char) -> Result<()> {
        self.out.push(TAG_CHAR);
        write_varint(&mut self.out, u64::from(v as u32));
        Ok(())
    }

    fn serialize_str(self, v: &str) -> Result<()> {
        self.out.push(TAG_STR);
        self.write_len_bytes(v.as_bytes());
        Ok(())
    }

    fn serialize_bytes(self, v: &[u8]) -> Result<()> {
        self.out.push(TAG_BYTES);
        self.write_len_bytes(v);
        Ok(())
    }

    fn serialize_none(self) -> Result<()> {
        self.out.push(TAG_NONE);
        Ok(())
    }

    fn serialize_some<T: ?Sized + Serialize>(self, value: &T) -> Result<()> {
        self.out.push(TAG_SOME);
        value.serialize(self)
    }

    fn serialize_unit(self) -> Result<()> {
        self.out.push(TAG_UNIT);
        Ok(())
    }

    fn serialize_unit_struct(self, _name: &'static str) -> Result<()> {
        self.out.push(TAG_UNIT);
        Ok(())
    }

    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
    ) -> Result<()> {
        self.out.push(TAG_UNIT_VARIANT);
        self.write_variant_sym(variant);
        Ok(())
    }

    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<()> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<()> {
        self.out.push(TAG_NEWTYPE_VARIANT);
        self.write_variant_sym(variant);
        value.serialize(self)
    }

    fn serialize_seq(self, len: Option<usize>) -> Result<Self::SerializeSeq> {
        let bounded = match len {
            Some(n) => {
                self.out.push(TAG_SEQ);
                write_varint(&mut self.out, n as u64);
                true
            }
            None => {
                self.out.push(TAG_SEQ_UNBOUNDED);
                false
            }
        };
        Ok(SeqEncoder { ser: self, bounded })
    }

    fn serialize_tuple(self, len: usize) -> Result<Self::SerializeTuple> {
        self.out.push(TAG_SEQ);
        write_varint(&mut self.out, len as u64);
        Ok(TupleEncoder { ser: self })
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleStruct> {
        self.serialize_tuple(len)
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleVariant> {
        self.out.push(TAG_TUPLE_VARIANT);
        self.write_variant_sym(variant);
        write_varint(&mut self.out, len as u64);
        Ok(TupleEncoder { ser: self })
    }

    fn serialize_map(self, len: Option<usize>) -> Result<Self::SerializeMap> {
        let bounded = match len {
            Some(n) => {
                self.out.push(TAG_MAP);
                write_varint(&mut self.out, n as u64);
                true
            }
            None => {
                self.out.push(TAG_MAP_UNBOUNDED);
                false
            }
        };
        Ok(MapEncoder { ser: self, bounded })
    }

    fn serialize_struct(self, _name: &'static str, _len: usize) -> Result<Self::SerializeStruct> {
        self.out.push(TAG_STRUCT);
        Ok(StructEncoder { ser: self })
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant> {
        self.out.push(TAG_STRUCT_VARIANT);
        self.write_variant_sym(variant);
        Ok(StructEncoder { ser: self })
    }
}

struct SeqEncoder<'a> {
    ser: &'a mut BinarySerializer,
    bounded: bool,
}

impl SerializeSeq for SeqEncoder<'_> {
    type Ok = ();
    type Error = CodecError;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<()> {
        value.serialize(&mut *self.ser)
    }

    fn end(self) -> Result<()> {
        if !self.bounded {
            self.ser.out.push(TAG_END);
        }
        Ok(())
    }
}

struct TupleEncoder<'a> {
    ser: &'a mut BinarySerializer,
}

impl SerializeTuple for TupleEncoder<'_> {
    type Ok = ();
    type Error = CodecError;

    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<()> {
        value.serialize(&mut *self.ser)
    }

    fn end(self) -> Result<()> {
        Ok(())
    }
}

impl SerializeTupleStruct for TupleEncoder<'_> {
    type Ok = ();
    type Error = CodecError;

    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<()> {
        value.serialize(&mut *self.ser)
    }

    fn end(self) -> Result<()> {
        Ok(())
    }
}

impl SerializeTupleVariant for TupleEncoder<'_> {
    type Ok = ();
    type Error = CodecError;

    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<()> {
        value.serialize(&mut *self.ser)
    }

    fn end(self) -> Result<()> {
        Ok(())
    }
}

struct MapEncoder<'a> {
    ser: &'a mut BinarySerializer,
    bounded: bool,
}

impl SerializeMap for MapEncoder<'_> {
    type Ok = ();
    type Error = CodecError;

    fn serialize_key<T: ?Sized + Serialize>(&mut self, key: &T) -> Result<()> {
        key.serialize(&mut *self.ser)
    }

    fn serialize_value<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<()> {
        value.serialize(&mut *self.ser)
    }

    fn end(self) -> Result<()> {
        if !self.bounded {
            self.ser.out.push(TAG_END);
        }
        Ok(())
    }
}

struct StructEncoder<'a> {
    ser: &'a mut BinarySerializer,
}

impl SerializeStruct for StructEncoder<'_> {
    type Ok = ();
    type Error = CodecError;

    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<()> {
        self.ser.write_field_sym(key);
        value.serialize(&mut *self.ser)
    }

    fn end(self) -> Result<()> {
        self.ser.out.push(TAG_END);
        Ok(())
    }
}

impl SerializeStructVariant for StructEncoder<'_> {
    type Ok = ();
    type Error = CodecError;

    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<()> {
        self.ser.write_field_sym(key);
        value.serialize(&mut *self.ser)
    }

    fn end(self) -> Result<()> {
        self.ser.out.push(TAG_END);
        Ok(())
    }
}

struct BinaryDeserializer<'de> {
    input: &'de [u8],
    pos: usize,
    syms: Vec<&'de str>,
    depth: usize,
}

impl<'de> BinaryDeserializer<'de> {
    #[inline]
    fn enter(&mut self) -> Result<()> {
        if self.depth >= MAX_DEPTH {
            return Err(CodecError("PLB1 nesting depth exceeded".to_string()));
        }
        self.depth += 1;
        Ok(())
    }

    #[inline]
    fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    #[inline]
    fn remaining(&self) -> usize {
        self.input.len().saturating_sub(self.pos)
    }

    #[inline]
    fn peek_byte(&self) -> Result<u8> {
        self.input
            .get(self.pos)
            .copied()
            .ok_or_else(|| CodecError("unexpected EOF in PLB1 stream".to_string()))
    }

    #[inline]
    fn read_byte(&mut self) -> Result<u8> {
        let byte = self.peek_byte()?;
        self.pos += 1;
        Ok(byte)
    }

    #[inline]
    fn read_exact(&mut self, len: usize) -> Result<&'de [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|&end| end <= self.input.len())
            .ok_or_else(|| CodecError("unexpected EOF reading PLB1 slice".to_string()))?;
        let slice = &self.input[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    #[inline]
    fn read_varint(&mut self) -> Result<u64> {
        let first = self.read_byte()?;
        if first < 0x80 {
            return Ok(u64::from(first));
        }
        self.read_varint_slow(first)
    }

    #[cold]
    #[inline(never)]
    fn read_varint_slow(&mut self, first: u8) -> Result<u64> {
        let mut value = u64::from(first & 0x7F);
        let mut shift = 7u32;
        loop {
            let byte = self.read_byte()?;
            let low = u64::from(byte & 0x7F);
            if shift >= 64 || (shift == 63 && low > 1) {
                return Err(CodecError("PLB1 varint overflow".to_string()));
            }
            value |= low << shift;
            if (byte & 0x80) == 0 {
                return Ok(value);
            }
            shift += 7;
        }
    }

    #[inline]
    fn read_len(&mut self) -> Result<usize> {
        let raw = self.read_varint()?;
        usize::try_from(raw).map_err(|_| CodecError("PLB1 length overflow".to_string()))
    }

    #[inline]
    fn read_str_body(&mut self) -> Result<&'de str> {
        let len = self.read_len()?;
        let bytes = self.read_exact(len)?;
        std::str::from_utf8(bytes)
            .map_err(|_| CodecError("invalid UTF-8 in PLB1 string".to_string()))
    }

    #[inline]
    fn read_variant_sym(&mut self) -> Result<&'de str> {
        let code = self.read_varint()?;
        if code == 0 {
            let name = self.read_str_body()?;
            self.syms.push(name);
            Ok(name)
        } else {
            let index = usize::try_from(code - 1)
                .map_err(|_| CodecError("PLB1 symbol id overflow".to_string()))?;
            self.syms
                .get(index)
                .copied()
                .ok_or_else(|| CodecError("PLB1 unknown symbol id".to_string()))
        }
    }

    #[inline]
    fn read_field_sym_or_end(&mut self) -> Result<Option<&'de str>> {
        let code = self.read_varint()?;
        match code {
            0 => Ok(None),
            1 => {
                let name = self.read_str_body()?;
                self.syms.push(name);
                Ok(Some(name))
            }
            other => {
                let index = usize::try_from(other - 2)
                    .map_err(|_| CodecError("PLB1 field symbol id overflow".to_string()))?;
                let name = self
                    .syms
                    .get(index)
                    .copied()
                    .ok_or_else(|| CodecError("PLB1 unknown field symbol id".to_string()))?;
                Ok(Some(name))
            }
        }
    }

    fn read_uint_after_tag(&mut self, tag: u8) -> Result<u64> {
        if (tag & TAG_SMALL_UINT_MASK) != 0 {
            Ok(u64::from(tag & 0x7F))
        } else if tag == TAG_UINT {
            self.read_varint()
        } else if tag == TAG_INT {
            let signed = zigzag_decode(self.read_varint()?);
            u64::try_from(signed)
                .map_err(|_| CodecError("negative integer for unsigned".to_string()))
        } else {
            Err(CodecError(format!(
                "expected unsigned integer, got tag 0x{tag:02x}"
            )))
        }
    }

    fn read_int_after_tag(&mut self, tag: u8) -> Result<i64> {
        if tag == TAG_INT {
            Ok(zigzag_decode(self.read_varint()?))
        } else if (tag & TAG_SMALL_UINT_MASK) != 0 {
            Ok(i64::from(tag & 0x7F))
        } else if tag == TAG_UINT {
            let unsigned = self.read_varint()?;
            i64::try_from(unsigned)
                .map_err(|_| CodecError("unsigned integer overflow for i64".to_string()))
        } else {
            Err(CodecError(format!(
                "expected signed integer, got tag 0x{tag:02x}"
            )))
        }
    }
}

impl<'de> de::Deserializer<'de> for &mut BinaryDeserializer<'de> {
    type Error = CodecError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        self.enter()?;
        let res = (|| {
            let tag = self.read_byte()?;
            if (tag & TAG_SMALL_UINT_MASK) != 0 {
                return visitor.visit_u64(u64::from(tag & 0x7F));
            }
            match tag {
                TAG_UNIT => visitor.visit_unit(),
                TAG_NONE => visitor.visit_none(),
                TAG_SOME => self.deserialize_any(visitor),
                TAG_FALSE => visitor.visit_bool(false),
                TAG_TRUE => visitor.visit_bool(true),
                TAG_UINT => {
                    let v = self.read_varint()?;
                    visitor.visit_u64(v)
                }
                TAG_INT => {
                    let v = zigzag_decode(self.read_varint()?);
                    visitor.visit_i64(v)
                }
                TAG_U128 => {
                    let bytes: [u8; 16] = self.read_exact(16)?.try_into().expect("16 bytes");
                    visitor.visit_u128(u128::from_le_bytes(bytes))
                }
                TAG_I128 => {
                    let bytes: [u8; 16] = self.read_exact(16)?.try_into().expect("16 bytes");
                    visitor.visit_i128(i128::from_le_bytes(bytes))
                }
                TAG_F32 => {
                    let bytes: [u8; 4] = self.read_exact(4)?.try_into().expect("4 bytes");
                    visitor.visit_f32(f32::from_le_bytes(bytes))
                }
                TAG_F64 => {
                    let bytes: [u8; 8] = self.read_exact(8)?.try_into().expect("8 bytes");
                    visitor.visit_f64(f64::from_le_bytes(bytes))
                }
                TAG_CHAR => {
                    let raw = u32::try_from(self.read_varint()?)
                        .map_err(|_| CodecError("PLB1 char overflow".to_string()))?;
                    let ch = char::from_u32(raw)
                        .ok_or_else(|| CodecError("PLB1 invalid char scalar".to_string()))?;
                    visitor.visit_char(ch)
                }
                TAG_STR => visitor.visit_borrowed_str(self.read_str_body()?),
                TAG_BYTES => {
                    let len = self.read_len()?;
                    visitor.visit_borrowed_bytes(self.read_exact(len)?)
                }
                TAG_SEQ => {
                    let len = self.read_len()?;
                    visitor.visit_seq(BinarySeqAccess {
                        de: self,
                        mode: SeqAccessMode::Bounded(len),
                    })
                }
                TAG_SEQ_UNBOUNDED => visitor.visit_seq(BinarySeqAccess {
                    de: self,
                    mode: SeqAccessMode::Unbounded,
                }),
                TAG_MAP => {
                    let len = self.read_len()?;
                    visitor.visit_map(BinaryMapAccess {
                        de: self,
                        mode: MapAccessMode::Bounded(len),
                    })
                }
                TAG_MAP_UNBOUNDED => visitor.visit_map(BinaryMapAccess {
                    de: self,
                    mode: MapAccessMode::Unbounded,
                }),
                TAG_STRUCT => visitor.visit_map(BinaryMapAccess {
                    de: self,
                    mode: MapAccessMode::StructFields,
                }),
                TAG_UNIT_VARIANT => {
                    let name = self.read_variant_sym()?;
                    visitor.visit_borrowed_str(name)
                }
                TAG_NEWTYPE_VARIANT => {
                    let name = self.read_variant_sym()?;
                    visitor.visit_map(BinaryMapAccess {
                        de: self,
                        mode: MapAccessMode::SingleVariant {
                            variant: Some(name),
                            kind: SingleVariantKind::Newtype,
                        },
                    })
                }
                TAG_TUPLE_VARIANT => {
                    let name = self.read_variant_sym()?;
                    let len = self.read_len()?;
                    visitor.visit_map(BinaryMapAccess {
                        de: self,
                        mode: MapAccessMode::SingleVariant {
                            variant: Some(name),
                            kind: SingleVariantKind::Tuple(len),
                        },
                    })
                }
                TAG_STRUCT_VARIANT => {
                    let name = self.read_variant_sym()?;
                    visitor.visit_map(BinaryMapAccess {
                        de: self,
                        mode: MapAccessMode::SingleVariant {
                            variant: Some(name),
                            kind: SingleVariantKind::Struct,
                        },
                    })
                }
                other => Err(CodecError(format!("unknown PLB1 tag 0x{other:02x}"))),
            }
        })();
        self.leave();
        res
    }

    fn deserialize_bool<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        match self.read_byte()? {
            TAG_FALSE => visitor.visit_bool(false),
            TAG_TRUE => visitor.visit_bool(true),
            other => Err(CodecError(format!("expected bool, got tag 0x{other:02x}"))),
        }
    }

    fn deserialize_i8<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let tag = self.read_byte()?;
        let v = i8::try_from(self.read_int_after_tag(tag)?)
            .map_err(|_| CodecError("PLB1 i8 overflow".to_string()))?;
        visitor.visit_i8(v)
    }

    fn deserialize_i16<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let tag = self.read_byte()?;
        let v = i16::try_from(self.read_int_after_tag(tag)?)
            .map_err(|_| CodecError("PLB1 i16 overflow".to_string()))?;
        visitor.visit_i16(v)
    }

    fn deserialize_i32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let tag = self.read_byte()?;
        let v = i32::try_from(self.read_int_after_tag(tag)?)
            .map_err(|_| CodecError("PLB1 i32 overflow".to_string()))?;
        visitor.visit_i32(v)
    }

    fn deserialize_i64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let tag = self.read_byte()?;
        visitor.visit_i64(self.read_int_after_tag(tag)?)
    }

    fn deserialize_i128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let tag = self.read_byte()?;
        if tag == TAG_I128 {
            let bytes: [u8; 16] = self.read_exact(16)?.try_into().expect("16 bytes");
            visitor.visit_i128(i128::from_le_bytes(bytes))
        } else {
            visitor.visit_i128(i128::from(self.read_int_after_tag(tag)?))
        }
    }

    fn deserialize_u8<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let tag = self.read_byte()?;
        let v = u8::try_from(self.read_uint_after_tag(tag)?)
            .map_err(|_| CodecError("PLB1 u8 overflow".to_string()))?;
        visitor.visit_u8(v)
    }

    fn deserialize_u16<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let tag = self.read_byte()?;
        let v = u16::try_from(self.read_uint_after_tag(tag)?)
            .map_err(|_| CodecError("PLB1 u16 overflow".to_string()))?;
        visitor.visit_u16(v)
    }

    fn deserialize_u32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let tag = self.read_byte()?;
        let v = u32::try_from(self.read_uint_after_tag(tag)?)
            .map_err(|_| CodecError("PLB1 u32 overflow".to_string()))?;
        visitor.visit_u32(v)
    }

    fn deserialize_u64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let tag = self.read_byte()?;
        visitor.visit_u64(self.read_uint_after_tag(tag)?)
    }

    fn deserialize_u128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let tag = self.read_byte()?;
        if tag == TAG_U128 {
            let bytes: [u8; 16] = self.read_exact(16)?.try_into().expect("16 bytes");
            visitor.visit_u128(u128::from_le_bytes(bytes))
        } else {
            visitor.visit_u128(u128::from(self.read_uint_after_tag(tag)?))
        }
    }

    fn deserialize_f32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let tag = self.read_byte()?;
        match tag {
            TAG_F32 => {
                let bytes: [u8; 4] = self.read_exact(4)?.try_into().expect("4 bytes");
                visitor.visit_f32(f32::from_le_bytes(bytes))
            }
            TAG_F64 => {
                let bytes: [u8; 8] = self.read_exact(8)?.try_into().expect("8 bytes");
                visitor.visit_f32(f64::from_le_bytes(bytes) as f32)
            }
            other => Err(CodecError(format!("expected f32, got tag 0x{other:02x}"))),
        }
    }

    fn deserialize_f64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let tag = self.read_byte()?;
        match tag {
            TAG_F64 => {
                let bytes: [u8; 8] = self.read_exact(8)?.try_into().expect("8 bytes");
                visitor.visit_f64(f64::from_le_bytes(bytes))
            }
            TAG_F32 => {
                let bytes: [u8; 4] = self.read_exact(4)?.try_into().expect("4 bytes");
                visitor.visit_f64(f64::from(f32::from_le_bytes(bytes)))
            }
            other => Err(CodecError(format!("expected f64, got tag 0x{other:02x}"))),
        }
    }

    fn deserialize_char<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let tag = self.read_byte()?;
        if tag == TAG_CHAR {
            let raw = u32::try_from(self.read_varint()?)
                .map_err(|_| CodecError("PLB1 char overflow".to_string()))?;
            let ch = char::from_u32(raw)
                .ok_or_else(|| CodecError("PLB1 invalid char scalar".to_string()))?;
            visitor.visit_char(ch)
        } else if tag == TAG_STR {
            let s = self.read_str_body()?;
            let mut chars = s.chars();
            match (chars.next(), chars.next()) {
                (Some(ch), None) => visitor.visit_char(ch),
                _ => Err(CodecError("expected single char string".to_string())),
            }
        } else {
            Err(CodecError(format!("expected char, got tag 0x{tag:02x}")))
        }
    }

    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let tag = self.read_byte()?;
        if tag == TAG_STR {
            visitor.visit_borrowed_str(self.read_str_body()?)
        } else {
            Err(CodecError(format!("expected str, got tag 0x{tag:02x}")))
        }
    }

    fn deserialize_string<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        self.deserialize_str(visitor)
    }

    fn deserialize_bytes<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let tag = self.read_byte()?;
        if tag == TAG_BYTES {
            let len = self.read_len()?;
            visitor.visit_borrowed_bytes(self.read_exact(len)?)
        } else if tag == TAG_SEQ {
            let len = self.read_len()?;
            visitor.visit_seq(BinarySeqAccess {
                de: self,
                mode: SeqAccessMode::Bounded(len),
            })
        } else {
            Err(CodecError(format!("expected bytes, got tag 0x{tag:02x}")))
        }
    }

    fn deserialize_byte_buf<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        self.deserialize_bytes(visitor)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let tag = self.peek_byte()?;
        match tag {
            TAG_NONE => {
                self.pos += 1;
                visitor.visit_none()
            }
            TAG_SOME => {
                self.pos += 1;
                self.enter()?;
                let res = visitor.visit_some(&mut *self);
                self.leave();
                res
            }
            // Support direct non-Option values (e.g. `serde_json::Value` round-trips).
            _ => {
                self.enter()?;
                let res = visitor.visit_some(&mut *self);
                self.leave();
                res
            }
        }
    }

    fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let tag = self.read_byte()?;
        if tag == TAG_UNIT || tag == TAG_NONE {
            visitor.visit_unit()
        } else {
            Err(CodecError(format!("expected unit, got tag 0x{tag:02x}")))
        }
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value> {
        self.deserialize_unit(visitor)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value> {
        self.enter()?;
        let res = visitor.visit_newtype_struct(&mut *self);
        self.leave();
        res
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        self.enter()?;
        let mode = match self.read_byte()? {
            TAG_SEQ => SeqAccessMode::Bounded(self.read_len()?),
            TAG_SEQ_UNBOUNDED => SeqAccessMode::Unbounded,
            other => {
                self.leave();
                return Err(CodecError(format!("expected seq, got tag 0x{other:02x}")));
            }
        };
        let res = visitor.visit_seq(BinarySeqAccess { de: self, mode });
        self.leave();
        res
    }

    fn deserialize_tuple<V: Visitor<'de>>(self, _len: usize, visitor: V) -> Result<V::Value> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        self.enter()?;
        let mode = match self.read_byte()? {
            TAG_MAP => MapAccessMode::Bounded(self.read_len()?),
            TAG_MAP_UNBOUNDED => MapAccessMode::Unbounded,
            TAG_STRUCT => MapAccessMode::StructFields,
            other => {
                self.leave();
                return Err(CodecError(format!("expected map, got tag 0x{other:02x}")));
            }
        };
        let res = visitor.visit_map(BinaryMapAccess { de: self, mode });
        self.leave();
        res
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value> {
        self.deserialize_map(visitor)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value> {
        self.enter()?;
        let res = (|| {
            let tag = self.read_byte()?;
            match tag {
                TAG_UNIT_VARIANT => {
                    let name = self.read_variant_sym()?;
                    visitor.visit_enum(BinaryEnumAccess {
                        de: self,
                        variant: name,
                        kind: EnumKind::Unit,
                    })
                }
                TAG_NEWTYPE_VARIANT => {
                    let name = self.read_variant_sym()?;
                    visitor.visit_enum(BinaryEnumAccess {
                        de: self,
                        variant: name,
                        kind: EnumKind::Newtype,
                    })
                }
                TAG_TUPLE_VARIANT => {
                    let name = self.read_variant_sym()?;
                    let len = self.read_len()?;
                    visitor.visit_enum(BinaryEnumAccess {
                        de: self,
                        variant: name,
                        kind: EnumKind::Tuple(len),
                    })
                }
                TAG_STRUCT_VARIANT => {
                    let name = self.read_variant_sym()?;
                    visitor.visit_enum(BinaryEnumAccess {
                        de: self,
                        variant: name,
                        kind: EnumKind::Struct,
                    })
                }
                TAG_STR => {
                    let name = self.read_str_body()?;
                    visitor.visit_enum(BinaryEnumAccess {
                        de: self,
                        variant: name,
                        kind: EnumKind::Unit,
                    })
                }
                other => Err(CodecError(format!("expected enum, got tag 0x{other:02x}"))),
            }
        })();
        self.leave();
        res
    }

    fn deserialize_identifier<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        self.deserialize_str(visitor)
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        self.deserialize_any(visitor)
    }
}

enum SeqAccessMode {
    Bounded(usize),
    Unbounded,
}

struct BinarySeqAccess<'a, 'de> {
    de: &'a mut BinaryDeserializer<'de>,
    mode: SeqAccessMode,
}

impl<'de> SeqAccess<'de> for BinarySeqAccess<'_, 'de> {
    type Error = CodecError;

    fn next_element_seed<T: DeserializeSeed<'de>>(&mut self, seed: T) -> Result<Option<T::Value>> {
        match &mut self.mode {
            SeqAccessMode::Bounded(remaining) => {
                if *remaining == 0 {
                    return Ok(None);
                }
                *remaining -= 1;
            }
            SeqAccessMode::Unbounded => {
                if self.de.peek_byte()? == TAG_END {
                    self.de.pos += 1;
                    return Ok(None);
                }
            }
        }
        seed.deserialize(&mut *self.de).map(Some)
    }

    fn size_hint(&self) -> Option<usize> {
        match self.mode {
            // Bound capacity hints by remaining input bytes so a corrupt length
            // prefix cannot trigger a giant pre-allocation.
            SeqAccessMode::Bounded(remaining) => Some(remaining.min(self.de.remaining())),
            SeqAccessMode::Unbounded => None,
        }
    }
}

enum MapAccessMode<'de> {
    Bounded(usize),
    Unbounded,
    StructFields,
    SingleVariant {
        variant: Option<&'de str>,
        kind: SingleVariantKind,
    },
}

struct BinaryMapAccess<'a, 'de> {
    de: &'a mut BinaryDeserializer<'de>,
    mode: MapAccessMode<'de>,
}

impl<'de> MapAccess<'de> for BinaryMapAccess<'_, 'de> {
    type Error = CodecError;

    fn next_key_seed<K: DeserializeSeed<'de>>(&mut self, seed: K) -> Result<Option<K::Value>> {
        match &mut self.mode {
            MapAccessMode::Bounded(remaining) => {
                if *remaining == 0 {
                    return Ok(None);
                }
                *remaining -= 1;
                seed.deserialize(&mut *self.de).map(Some)
            }
            MapAccessMode::Unbounded => {
                if self.de.peek_byte()? == TAG_END {
                    self.de.pos += 1;
                    return Ok(None);
                }
                seed.deserialize(&mut *self.de).map(Some)
            }
            MapAccessMode::StructFields => {
                let Some(name) = self.de.read_field_sym_or_end()? else {
                    return Ok(None);
                };
                seed.deserialize(BorrowedStrDeserializer(name)).map(Some)
            }
            MapAccessMode::SingleVariant { variant, .. } => {
                let Some(name) = variant.take() else {
                    return Ok(None);
                };
                seed.deserialize(BorrowedStrDeserializer(name)).map(Some)
            }
        }
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value> {
        match self.mode {
            MapAccessMode::SingleVariant {
                kind: SingleVariantKind::Tuple(len),
                ..
            } => seed.deserialize(TuplePayloadDeserializer { de: self.de, len }),
            MapAccessMode::SingleVariant {
                kind: SingleVariantKind::Struct,
                ..
            } => seed.deserialize(StructPayloadDeserializer { de: self.de }),
            MapAccessMode::Bounded(_)
            | MapAccessMode::Unbounded
            | MapAccessMode::StructFields
            | MapAccessMode::SingleVariant {
                kind: SingleVariantKind::Newtype,
                ..
            } => seed.deserialize(&mut *self.de),
        }
    }

    fn size_hint(&self) -> Option<usize> {
        match self.mode {
            MapAccessMode::Bounded(remaining) => Some(remaining.min(self.de.remaining() / 2)),
            MapAccessMode::Unbounded
            | MapAccessMode::StructFields
            | MapAccessMode::SingleVariant { .. } => None,
        }
    }
}

struct BorrowedStrDeserializer<'de>(&'de str);

impl<'de> de::Deserializer<'de> for BorrowedStrDeserializer<'de> {
    type Error = CodecError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        visitor.visit_borrowed_str(self.0)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map struct enum identifier ignored_any
    }
}

enum EnumKind {
    Unit,
    Newtype,
    Tuple(usize),
    Struct,
}

struct BinaryEnumAccess<'a, 'de> {
    de: &'a mut BinaryDeserializer<'de>,
    variant: &'de str,
    kind: EnumKind,
}

impl<'de> EnumAccess<'de> for BinaryEnumAccess<'_, 'de> {
    type Error = CodecError;
    type Variant = Self;

    fn variant_seed<V: DeserializeSeed<'de>>(self, seed: V) -> Result<(V::Value, Self::Variant)> {
        let value = seed.deserialize(BorrowedStrDeserializer(self.variant))?;
        Ok((value, self))
    }
}

impl<'de> VariantAccess<'de> for BinaryEnumAccess<'_, 'de> {
    type Error = CodecError;

    fn unit_variant(self) -> Result<()> {
        match self.kind {
            EnumKind::Unit => Ok(()),
            _ => Err(CodecError("expected unit variant".to_string())),
        }
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value> {
        match self.kind {
            EnumKind::Newtype => seed.deserialize(&mut *self.de),
            _ => Err(CodecError("expected newtype variant".to_string())),
        }
    }

    fn tuple_variant<V: Visitor<'de>>(self, _len: usize, visitor: V) -> Result<V::Value> {
        match self.kind {
            EnumKind::Tuple(len) => visitor.visit_seq(BinarySeqAccess {
                de: self.de,
                mode: SeqAccessMode::Bounded(len),
            }),
            _ => Err(CodecError("expected tuple variant".to_string())),
        }
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value> {
        match self.kind {
            EnumKind::Struct => visitor.visit_map(BinaryMapAccess {
                de: self.de,
                mode: MapAccessMode::StructFields,
            }),
            _ => Err(CodecError("expected struct variant".to_string())),
        }
    }
}

#[derive(Clone, Copy)]
enum SingleVariantKind {
    Newtype,
    Tuple(usize),
    Struct,
}

struct TuplePayloadDeserializer<'a, 'de> {
    de: &'a mut BinaryDeserializer<'de>,
    len: usize,
}

impl<'de> de::Deserializer<'de> for TuplePayloadDeserializer<'_, 'de> {
    type Error = CodecError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        visitor.visit_seq(BinarySeqAccess {
            de: self.de,
            mode: SeqAccessMode::Bounded(self.len),
        })
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map struct enum identifier ignored_any
    }
}

struct StructPayloadDeserializer<'a, 'de> {
    de: &'a mut BinaryDeserializer<'de>,
}

impl<'de> de::Deserializer<'de> for StructPayloadDeserializer<'_, 'de> {
    type Error = CodecError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        visitor.visit_map(BinaryMapAccess {
            de: self.de,
            mode: MapAccessMode::StructFields,
        })
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map struct enum identifier ignored_any
    }
}

#[cfg(any(feature = "engine", test))]
struct FastSerializer {
    out: Vec<u8>,
}

#[cfg(any(feature = "engine", test))]
impl FastSerializer {
    #[inline]
    fn write_len_bytes(&mut self, bytes: &[u8]) {
        write_varint(&mut self.out, bytes.len() as u64);
        self.out.extend_from_slice(bytes);
    }
}

#[cfg(any(feature = "engine", test))]
impl ser::Serializer for &mut FastSerializer {
    type Ok = ();
    type Error = CodecError;
    type SerializeSeq = Self;
    type SerializeTuple = Self;
    type SerializeTupleStruct = Self;
    type SerializeTupleVariant = Self;
    type SerializeMap = Self;
    type SerializeStruct = Self;
    type SerializeStructVariant = Self;

    #[inline]
    fn serialize_bool(self, v: bool) -> Result<()> {
        self.out.push(u8::from(v));
        Ok(())
    }

    #[inline]
    fn serialize_i8(self, v: i8) -> Result<()> {
        self.out.push(v as u8);
        Ok(())
    }

    #[inline]
    fn serialize_i16(self, v: i16) -> Result<()> {
        write_varint(&mut self.out, zigzag_encode(i64::from(v)));
        Ok(())
    }

    #[inline]
    fn serialize_i32(self, v: i32) -> Result<()> {
        write_varint(&mut self.out, zigzag_encode(i64::from(v)));
        Ok(())
    }

    #[inline]
    fn serialize_i64(self, v: i64) -> Result<()> {
        write_varint(&mut self.out, zigzag_encode(v));
        Ok(())
    }

    #[inline]
    fn serialize_i128(self, v: i128) -> Result<()> {
        self.out.extend_from_slice(&v.to_le_bytes());
        Ok(())
    }

    #[inline]
    fn serialize_u8(self, v: u8) -> Result<()> {
        self.out.push(v);
        Ok(())
    }

    #[inline]
    fn serialize_u16(self, v: u16) -> Result<()> {
        write_varint(&mut self.out, u64::from(v));
        Ok(())
    }

    #[inline]
    fn serialize_u32(self, v: u32) -> Result<()> {
        write_varint(&mut self.out, u64::from(v));
        Ok(())
    }

    #[inline]
    fn serialize_u64(self, v: u64) -> Result<()> {
        write_varint(&mut self.out, v);
        Ok(())
    }

    #[inline]
    fn serialize_u128(self, v: u128) -> Result<()> {
        self.out.extend_from_slice(&v.to_le_bytes());
        Ok(())
    }

    #[inline]
    fn serialize_f32(self, v: f32) -> Result<()> {
        self.out.extend_from_slice(&v.to_le_bytes());
        Ok(())
    }

    #[inline]
    fn serialize_f64(self, v: f64) -> Result<()> {
        self.out.extend_from_slice(&v.to_le_bytes());
        Ok(())
    }

    #[inline]
    fn serialize_char(self, v: char) -> Result<()> {
        write_varint(&mut self.out, u64::from(v as u32));
        Ok(())
    }

    #[inline]
    fn serialize_str(self, v: &str) -> Result<()> {
        self.write_len_bytes(v.as_bytes());
        Ok(())
    }

    #[inline]
    fn serialize_bytes(self, v: &[u8]) -> Result<()> {
        self.write_len_bytes(v);
        Ok(())
    }

    #[inline]
    fn serialize_none(self) -> Result<()> {
        self.out.push(0);
        Ok(())
    }

    #[inline]
    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<()> {
        self.out.push(1);
        value.serialize(self)
    }

    #[inline]
    fn serialize_unit(self) -> Result<()> {
        Ok(())
    }

    #[inline]
    fn serialize_unit_struct(self, _name: &'static str) -> Result<()> {
        Ok(())
    }

    #[inline]
    fn serialize_unit_variant(
        self,
        _name: &'static str,
        variant_index: u32,
        _variant: &'static str,
    ) -> Result<()> {
        write_varint(&mut self.out, u64::from(variant_index));
        Ok(())
    }

    #[inline]
    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<()> {
        value.serialize(self)
    }

    #[inline]
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        variant_index: u32,
        _variant: &'static str,
        value: &T,
    ) -> Result<()> {
        write_varint(&mut self.out, u64::from(variant_index));
        value.serialize(self)
    }

    #[inline]
    fn serialize_seq(self, len: Option<usize>) -> Result<Self::SerializeSeq> {
        let len = len.ok_or_else(|| CodecError("PLF1 requires known sequence length".into()))?;
        write_varint(&mut self.out, len as u64);
        Ok(self)
    }

    #[inline]
    fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple> {
        Ok(self)
    }

    #[inline]
    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleStruct> {
        Ok(self)
    }

    #[inline]
    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        variant_index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant> {
        write_varint(&mut self.out, u64::from(variant_index));
        Ok(self)
    }

    #[inline]
    fn serialize_map(self, len: Option<usize>) -> Result<Self::SerializeMap> {
        let len = len.ok_or_else(|| CodecError("PLF1 requires known map length".into()))?;
        write_varint(&mut self.out, len as u64);
        Ok(self)
    }

    #[inline]
    fn serialize_struct(self, _name: &'static str, _len: usize) -> Result<Self::SerializeStruct> {
        Ok(self)
    }

    #[inline]
    fn serialize_struct_variant(
        self,
        _name: &'static str,
        variant_index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant> {
        write_varint(&mut self.out, u64::from(variant_index));
        Ok(self)
    }
}

#[cfg(any(feature = "engine", test))]
impl ser::SerializeSeq for &mut FastSerializer {
    type Ok = ();
    type Error = CodecError;
    #[inline]
    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        value.serialize(&mut **self)
    }
    #[inline]
    fn end(self) -> Result<()> {
        Ok(())
    }
}

#[cfg(any(feature = "engine", test))]
impl ser::SerializeTuple for &mut FastSerializer {
    type Ok = ();
    type Error = CodecError;
    #[inline]
    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        value.serialize(&mut **self)
    }
    #[inline]
    fn end(self) -> Result<()> {
        Ok(())
    }
}

#[cfg(any(feature = "engine", test))]
impl ser::SerializeTupleStruct for &mut FastSerializer {
    type Ok = ();
    type Error = CodecError;
    #[inline]
    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        value.serialize(&mut **self)
    }
    #[inline]
    fn end(self) -> Result<()> {
        Ok(())
    }
}

#[cfg(any(feature = "engine", test))]
impl ser::SerializeTupleVariant for &mut FastSerializer {
    type Ok = ();
    type Error = CodecError;
    #[inline]
    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        value.serialize(&mut **self)
    }
    #[inline]
    fn end(self) -> Result<()> {
        Ok(())
    }
}

#[cfg(any(feature = "engine", test))]
impl ser::SerializeMap for &mut FastSerializer {
    type Ok = ();
    type Error = CodecError;
    #[inline]
    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<()> {
        key.serialize(&mut **self)
    }
    #[inline]
    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        value.serialize(&mut **self)
    }
    #[inline]
    fn end(self) -> Result<()> {
        Ok(())
    }
}

#[cfg(any(feature = "engine", test))]
impl ser::SerializeStruct for &mut FastSerializer {
    type Ok = ();
    type Error = CodecError;
    #[inline]
    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        _key: &'static str,
        value: &T,
    ) -> Result<()> {
        value.serialize(&mut **self)
    }
    #[inline]
    fn end(self) -> Result<()> {
        Ok(())
    }
}

#[cfg(any(feature = "engine", test))]
impl ser::SerializeStructVariant for &mut FastSerializer {
    type Ok = ();
    type Error = CodecError;
    #[inline]
    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        _key: &'static str,
        value: &T,
    ) -> Result<()> {
        value.serialize(&mut **self)
    }
    #[inline]
    fn end(self) -> Result<()> {
        Ok(())
    }
}

struct FastDeserializer<'de> {
    input: &'de [u8],
    pos: usize,
    depth: usize,
}

impl<'de> FastDeserializer<'de> {
    #[inline]
    fn read_byte(&mut self) -> Result<u8> {
        let byte = *self
            .input
            .get(self.pos)
            .ok_or_else(|| CodecError("unexpected EOF in PLF1 stream".to_string()))?;
        self.pos += 1;
        Ok(byte)
    }

    #[inline]
    fn read_slice(&mut self, len: usize) -> Result<&'de [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| CodecError("PLF1 slice length overflow".to_string()))?;
        let slice = self
            .input
            .get(self.pos..end)
            .ok_or_else(|| CodecError("unexpected EOF in PLF1 slice".to_string()))?;
        self.pos = end;
        Ok(slice)
    }

    #[inline]
    fn read_varint(&mut self) -> Result<u64> {
        let first = self.read_byte()?;
        if first < 0x80 {
            return Ok(u64::from(first));
        }
        self.read_varint_slow(first)
    }

    #[cold]
    #[inline(never)]
    fn read_varint_slow(&mut self, first: u8) -> Result<u64> {
        let mut value = u64::from(first & 0x7F);
        let mut shift = 7u32;
        loop {
            let byte = self.read_byte()?;
            if shift >= 64 || (shift == 63 && byte > 1) {
                return Err(CodecError("PLF1 varint overflow".to_string()));
            }
            value |= u64::from(byte & 0x7F) << shift;
            if byte < 0x80 {
                return Ok(value);
            }
            shift += 7;
        }
    }

    #[inline]
    fn read_usize(&mut self) -> Result<usize> {
        usize::try_from(self.read_varint()?)
            .map_err(|_| CodecError("PLF1 length exceeds usize".to_string()))
    }

    #[inline]
    fn read_str(&mut self) -> Result<&'de str> {
        let len = self.read_usize()?;
        let bytes = self.read_slice(len)?;
        std::str::from_utf8(bytes)
            .map_err(|error| CodecError(format!("invalid UTF-8 in PLF1 stream: {error}")))
    }

    #[inline]
    fn enter(&mut self) -> Result<()> {
        if self.depth >= MAX_DEPTH {
            return Err(CodecError("PLF1 nesting depth exceeded".to_string()));
        }
        self.depth += 1;
        Ok(())
    }

    #[inline]
    fn leave(&mut self) {
        self.depth -= 1;
    }
}

impl<'de> de::Deserializer<'de> for &mut FastDeserializer<'de> {
    type Error = CodecError;

    fn deserialize_any<V: Visitor<'de>>(self, _visitor: V) -> Result<V::Value> {
        Err(CodecError(
            "PLF1 does not support deserialize_any".to_string(),
        ))
    }

    #[inline]
    fn deserialize_bool<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        match self.read_byte()? {
            0 => visitor.visit_bool(false),
            1 => visitor.visit_bool(true),
            other => Err(CodecError(format!("invalid PLF1 bool tag {other}"))),
        }
    }

    #[inline]
    fn deserialize_i8<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        visitor.visit_i8(self.read_byte()? as i8)
    }

    #[inline]
    fn deserialize_i16<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let raw = zigzag_decode(self.read_varint()?);
        let val =
            i16::try_from(raw).map_err(|_| CodecError("PLF1 i16 out of range".to_string()))?;
        visitor.visit_i16(val)
    }

    #[inline]
    fn deserialize_i32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let raw = zigzag_decode(self.read_varint()?);
        let val =
            i32::try_from(raw).map_err(|_| CodecError("PLF1 i32 out of range".to_string()))?;
        visitor.visit_i32(val)
    }

    #[inline]
    fn deserialize_i64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        visitor.visit_i64(zigzag_decode(self.read_varint()?))
    }

    #[inline]
    fn deserialize_i128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let slice = self.read_slice(16)?;
        let bytes: [u8; 16] = slice
            .try_into()
            .map_err(|_| CodecError("i128 slice".into()))?;
        visitor.visit_i128(i128::from_le_bytes(bytes))
    }

    #[inline]
    fn deserialize_u8<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        visitor.visit_u8(self.read_byte()?)
    }

    #[inline]
    fn deserialize_u16<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let val = u16::try_from(self.read_varint()?)
            .map_err(|_| CodecError("PLF1 u16 out of range".to_string()))?;
        visitor.visit_u16(val)
    }

    #[inline]
    fn deserialize_u32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let val = u32::try_from(self.read_varint()?)
            .map_err(|_| CodecError("PLF1 u32 out of range".to_string()))?;
        visitor.visit_u32(val)
    }

    #[inline]
    fn deserialize_u64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        visitor.visit_u64(self.read_varint()?)
    }

    #[inline]
    fn deserialize_u128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let slice = self.read_slice(16)?;
        let bytes: [u8; 16] = slice
            .try_into()
            .map_err(|_| CodecError("u128 slice".into()))?;
        visitor.visit_u128(u128::from_le_bytes(bytes))
    }

    #[inline]
    fn deserialize_f32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let slice = self.read_slice(4)?;
        let bytes: [u8; 4] = slice
            .try_into()
            .map_err(|_| CodecError("f32 slice".into()))?;
        visitor.visit_f32(f32::from_le_bytes(bytes))
    }

    #[inline]
    fn deserialize_f64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let slice = self.read_slice(8)?;
        let bytes: [u8; 8] = slice
            .try_into()
            .map_err(|_| CodecError("f64 slice".into()))?;
        visitor.visit_f64(f64::from_le_bytes(bytes))
    }

    #[inline]
    fn deserialize_char<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let code = u32::try_from(self.read_varint()?)
            .map_err(|_| CodecError("PLF1 char out of range".to_string()))?;
        let ch = char::from_u32(code)
            .ok_or_else(|| CodecError(format!("invalid PLF1 unicode scalar {code}")))?;
        visitor.visit_char(ch)
    }

    #[inline]
    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        visitor.visit_borrowed_str(self.read_str()?)
    }

    #[inline]
    fn deserialize_string<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        visitor.visit_borrowed_str(self.read_str()?)
    }

    #[inline]
    fn deserialize_bytes<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let len = self.read_usize()?;
        visitor.visit_borrowed_bytes(self.read_slice(len)?)
    }

    #[inline]
    fn deserialize_byte_buf<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let len = self.read_usize()?;
        visitor.visit_borrowed_bytes(self.read_slice(len)?)
    }

    #[inline]
    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        match self.read_byte()? {
            0 => visitor.visit_none(),
            1 => {
                self.enter()?;
                let value = visitor.visit_some(&mut *self);
                self.leave();
                value
            }
            other => Err(CodecError(format!("invalid PLF1 option tag {other}"))),
        }
    }

    #[inline]
    fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        visitor.visit_unit()
    }

    #[inline]
    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value> {
        visitor.visit_unit()
    }

    #[inline]
    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value> {
        visitor.visit_newtype_struct(self)
    }

    #[inline]
    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let len = self.read_usize()?;
        self.enter()?;
        let value = visitor.visit_seq(FastSeqAccess {
            de: self,
            remaining: len,
        });
        self.leave();
        value
    }

    #[inline]
    fn deserialize_tuple<V: Visitor<'de>>(self, len: usize, visitor: V) -> Result<V::Value> {
        self.enter()?;
        let value = visitor.visit_seq(FastSeqAccess {
            de: self,
            remaining: len,
        });
        self.leave();
        value
    }

    #[inline]
    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value> {
        self.deserialize_tuple(len, visitor)
    }

    #[inline]
    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let len = self.read_usize()?;
        self.enter()?;
        let value = visitor.visit_map(FastMapAccess {
            de: self,
            remaining: len,
        });
        self.leave();
        value
    }

    #[inline]
    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value> {
        self.enter()?;
        let value = visitor.visit_seq(FastSeqAccess {
            de: self,
            remaining: fields.len(),
        });
        self.leave();
        value
    }

    #[inline]
    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value> {
        self.enter()?;
        let value = visitor.visit_enum(FastEnumAccess { de: self });
        self.leave();
        value
    }

    fn deserialize_identifier<V: Visitor<'de>>(self, _visitor: V) -> Result<V::Value> {
        Err(CodecError(
            "PLF1 does not support deserialize_identifier".to_string(),
        ))
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, _visitor: V) -> Result<V::Value> {
        Err(CodecError(
            "PLF1 does not support deserialize_ignored_any".to_string(),
        ))
    }
}

struct FastSeqAccess<'a, 'de> {
    de: &'a mut FastDeserializer<'de>,
    remaining: usize,
}

impl<'de> SeqAccess<'de> for FastSeqAccess<'_, 'de> {
    type Error = CodecError;

    #[inline]
    fn next_element_seed<T: DeserializeSeed<'de>>(&mut self, seed: T) -> Result<Option<T::Value>> {
        if self.remaining == 0 {
            return Ok(None);
        }
        self.remaining -= 1;
        seed.deserialize(&mut *self.de).map(Some)
    }

    #[inline]
    fn size_hint(&self) -> Option<usize> {
        let bytes_left = self.de.input.len().saturating_sub(self.de.pos);
        Some(self.remaining.min(bytes_left))
    }
}

struct FastMapAccess<'a, 'de> {
    de: &'a mut FastDeserializer<'de>,
    remaining: usize,
}

impl<'de> MapAccess<'de> for FastMapAccess<'_, 'de> {
    type Error = CodecError;

    #[inline]
    fn next_key_seed<K: DeserializeSeed<'de>>(&mut self, seed: K) -> Result<Option<K::Value>> {
        if self.remaining == 0 {
            return Ok(None);
        }
        self.remaining -= 1;
        seed.deserialize(&mut *self.de).map(Some)
    }

    #[inline]
    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value> {
        seed.deserialize(&mut *self.de)
    }

    #[inline]
    fn size_hint(&self) -> Option<usize> {
        let bytes_left = self.de.input.len().saturating_sub(self.de.pos);
        Some(self.remaining.min(bytes_left))
    }
}

struct FastEnumAccess<'a, 'de> {
    de: &'a mut FastDeserializer<'de>,
}

impl<'de> EnumAccess<'de> for FastEnumAccess<'_, 'de> {
    type Error = CodecError;
    type Variant = Self;

    #[inline]
    fn variant_seed<V: DeserializeSeed<'de>>(self, seed: V) -> Result<(V::Value, Self::Variant)> {
        let index = u32::try_from(self.de.read_varint()?)
            .map_err(|_| CodecError("PLF1 enum variant index out of range".to_string()))?;
        let val = seed.deserialize(de::value::U32Deserializer::<CodecError>::new(index))?;
        Ok((val, self))
    }
}

impl<'de> VariantAccess<'de> for FastEnumAccess<'_, 'de> {
    type Error = CodecError;

    #[inline]
    fn unit_variant(self) -> Result<()> {
        Ok(())
    }

    #[inline]
    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value> {
        seed.deserialize(self.de)
    }

    #[inline]
    fn tuple_variant<V: Visitor<'de>>(self, len: usize, visitor: V) -> Result<V::Value> {
        de::Deserializer::deserialize_tuple(self.de, len, visitor)
    }

    #[inline]
    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value> {
        de::Deserializer::deserialize_struct(self.de, "", fields, visitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};
    use std::collections::BTreeMap;

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    enum SampleEnum {
        Unit,
        Newtype(u64),
        Tuple(String, i32),
        Struct { flag: bool, note: Option<String> },
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct Inner {
        #[serde(default)]
        extra: i64,
        #[serde(skip_serializing_if = "Option::is_none")]
        optional: Option<String>,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct SamplePayload {
        small_ints: Vec<u32>,
        big_ints: Vec<u64>,
        signed: Vec<i64>,
        floats: (f32, f64),
        ch: char,
        enums: Vec<SampleEnum>,
        #[serde(flatten)]
        flattened: Inner,
        map: BTreeMap<String, Vec<u8>>,
        json_val: serde_json::Value,
    }

    #[test]
    fn round_trips_complex_serde_types_including_flatten_and_json_value() {
        let mut map = BTreeMap::new();
        map.insert("k1".to_string(), vec![1, 2, 3]);
        map.insert("k2".to_string(), Vec::new());
        let original = SamplePayload {
            small_ints: vec![0, 1, 127, 128, u32::MAX],
            big_ints: vec![0, 127, 128, 16_384, u64::MAX],
            signed: vec![0, -1, 1, -64, 64, i64::MIN, i64::MAX],
            floats: (1.5, -2.25),
            ch: 'λ',
            enums: vec![
                SampleEnum::Unit,
                SampleEnum::Newtype(42),
                SampleEnum::Tuple("pair".to_string(), -7),
                SampleEnum::Struct {
                    flag: true,
                    note: Some("ok".to_string()),
                },
                SampleEnum::Struct {
                    flag: false,
                    note: None,
                },
            ],
            flattened: Inner {
                extra: -99,
                optional: None,
            },
            map,
            json_val: serde_json::json!({
                "nested": [true, null, 123, -456, "hello"],
                "empty": {}
            }),
        };

        let encoded = to_vec(&original).expect("encode");
        let decoded: SamplePayload = from_slice(&encoded).expect("decode");
        assert_eq!(decoded, original);

        // Also verifies deserialize_any compatibility.
        let as_json: serde_json::Value = from_slice(&encoded).expect("decode as Value");
        assert!(as_json.is_object());
    }

    #[test]
    fn rejects_corrupt_magic_truncated_inputs_and_trailing_bytes() {
        let mut encoded = to_vec(&vec![1u32, 2, 3]).expect("encode");
        assert!(from_slice::<Vec<u32>>(b"BAD!").is_err());
        assert!(from_slice::<Vec<u32>>(&encoded[..encoded.len() - 1]).is_err());
        encoded.push(0x01);
        assert!(from_slice::<Vec<u32>>(&encoded).is_err());
    }

    #[test]
    fn fast_hash_128_is_deterministic_and_sensitive_to_every_byte_and_domain() {
        let a = fast_hash_128_hex(b"domain-a", b"hello world 0123456789abcdef");
        let b = fast_hash_128_hex(b"domain-a", b"hello world 0123456789abcdef");
        let c = fast_hash_128_hex(b"domain-a", b"hello world 0123456789abcdee");
        let d = fast_hash_128_hex(b"domain-b", b"hello world 0123456789abcdef");
        assert_eq!(a.len(), 32);
        assert!(a.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
    }

    #[test]
    fn fast_codec_round_trips_positional_types_and_rejects_corruption() {
        #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
        struct PlainRecord {
            ints: Vec<u32>,
            signed: Vec<i64>,
            floats: (f32, f64),
            ch: char,
            enums: Vec<SampleEnum>,
            map: BTreeMap<String, Vec<u8>>,
            opt_some: Option<String>,
            opt_none: Option<u64>,
        }

        let mut map = BTreeMap::new();
        map.insert("a".to_string(), vec![0, 255]);
        map.insert("b".to_string(), Vec::new());
        let original = PlainRecord {
            ints: vec![0, 1, 127, 128, u32::MAX],
            signed: vec![0, -1, 1, -64, 64, i64::MIN, i64::MAX],
            floats: (1.25, -4.5),
            ch: 'λ',
            enums: vec![
                SampleEnum::Unit,
                SampleEnum::Newtype(42),
                SampleEnum::Tuple("pair".to_string(), -7),
                SampleEnum::Struct {
                    flag: true,
                    note: Some("ok".to_string()),
                },
                SampleEnum::Struct {
                    flag: false,
                    note: None,
                },
            ],
            map,
            opt_some: Some("hello".to_string()),
            opt_none: None,
        };

        let mut encoded = fast_to_vec_with_capacity(&original, 64).expect("encode");
        let decoded: PlainRecord = fast_from_slice(&encoded).expect("decode");
        assert_eq!(decoded, original);
        assert!(fast_from_slice::<PlainRecord>(b"BAD!").is_err());
        assert!(fast_from_slice::<PlainRecord>(&encoded[..encoded.len() - 1]).is_err());
        encoded.push(0x00);
        assert!(fast_from_slice::<PlainRecord>(&encoded).is_err());
    }

    #[cfg(feature = "engine")]
    #[test]
    fn chunked_fast_round_trips_small_and_parallel_slices_and_rejects_corruption() {
        #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
        struct Header {
            schema: String,
            count: u64,
        }

        for len in [0usize, 1, 17, 64, 257] {
            let items: Vec<(u32, String)> =
                (0..len).map(|i| (i as u32, format!("item-{i}"))).collect();
            let header = Header {
                schema: "test-v1".to_string(),
                count: len as u64,
            };
            let encoded = encode_chunked_fast_with(&header, &items, |chunk| {
                fast_to_vec_with_capacity(chunk, 64)
            })
            .expect("encode chunked");
            let (decoded_header, decoded_items): (Header, Vec<(u32, String)>) =
                decode_chunked_fast_with(&encoded, |chunk| fast_from_slice(chunk))
                    .expect("decode chunked");
            assert_eq!(decoded_header, header);
            assert_eq!(decoded_items, items);

            assert!(
                decode_chunked_fast_with::<Header, (u32, String), _>(b"BAD!", |chunk| {
                    fast_from_slice(chunk)
                })
                .is_err()
            );
            assert!(
                decode_chunked_fast_with::<Header, (u32, String), _>(
                    &encoded[..encoded.len() - 1],
                    |chunk| fast_from_slice(chunk)
                )
                .is_err()
            );
            let mut trailing = encoded.clone();
            trailing.push(0xFF);
            assert!(
                decode_chunked_fast_with::<Header, (u32, String), _>(&trailing, |chunk| {
                    fast_from_slice(chunk)
                })
                .is_err()
            );
        }
    }
}
