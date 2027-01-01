//! MS-XCA §2.2.4: one LZ77+Huffman block of up to 64 KiB.

pub(crate) const MAX_OUTPUT: usize = 64 * 1024;
const TABLE_BYTES: usize = 256;
const LOOKUP_SIZE: usize = 1 << 15;

struct BitStream<'a> {
    rest: &'a [u8],
    bits: u32,
    extra: u32,
}

impl BitStream<'_> {
    fn read<const N: usize>(&mut self) -> Result<[u8; N], &'static str> {
        let (head, rest) = self.rest.split_first_chunk().ok_or("truncated MS_XPRESS block")?;
        self.rest = rest;
        Ok(*head)
    }

    fn take(&mut self, n: u32) -> Result<usize, &'static str> {
        if n == 0 {
            return Ok(0);
        }
        let value = (self.bits >> (32 - n)) as usize;
        self.bits <<= n;
        if n > self.extra {
            let shift = n - self.extra;
            self.bits |= u32::from(u16::from_le_bytes(self.read()?)) << shift;
            self.extra = 16 - shift;
        } else {
            self.extra -= n;
        }
        Ok(value)
    }
}

/// The caller supplies the exact output length. The last symbol is 256 (end of block),
/// which has a different meaning while the decoder is still writing output.
pub(crate) fn decompress(input: &[u8], size: usize) -> Result<Vec<u8>, &'static str> {
    if size == 0 || size > MAX_OUTPUT {
        return Err("invalid MS_XPRESS output size");
    }
    let (table, input) = input.split_first_chunk::<TABLE_BYTES>().ok_or("truncated MS_XPRESS Huffman table")?;
    let mut lengths = [0u8; 512];
    let mut counts = [0usize; 16];
    for (pair, &byte) in lengths.as_chunks_mut::<2>().0.iter_mut().zip(table) {
        *pair = [byte & 15, byte >> 4];
        counts[pair[0] as usize] += 1;
        counts[pair[1] as usize] += 1;
    }
    let mut starts = [0usize; 16];
    let mut entries = 0;
    for n in 1..=15 {
        starts[n] = entries;
        entries += counts[n] << (15 - n);
    }
    if entries != LOOKUP_SIZE {
        return Err("invalid MS_XPRESS Huffman table");
    }
    let mut lookup = vec![0u16; LOOKUP_SIZE];
    for (symbol, &n) in lengths.iter().enumerate().filter(|(_, n)| **n != 0) {
        let start = &mut starts[n as usize];
        let end = *start + (1 << (15 - n));
        lookup[*start..end].fill(symbol as u16);
        *start = end;
    }

    let mut stream = BitStream { rest: input, bits: 0, extra: 16 };
    let high = u32::from(u16::from_le_bytes(stream.read()?));
    let low = u32::from(u16::from_le_bytes(stream.read()?));
    stream.bits = (high << 16) | low;
    let mut output = Vec::with_capacity(size);
    while output.len() < size {
        let symbol = lookup[(stream.bits >> 17) as usize] as usize;
        stream.take(u32::from(lengths[symbol]))?;
        if symbol < 256 {
            output.push(symbol as u8);
            continue;
        }

        let mut len = symbol & 15;
        if len == 15 {
            let [extended] = stream.read()?;
            len = if extended == 255 {
                let long = usize::from(u16::from_le_bytes(stream.read()?));
                if long < 15 {
                    return Err("invalid MS_XPRESS match length");
                }
                long
            } else {
                usize::from(extended) + 15
            };
        }
        len += 3;
        let offset_bits = ((symbol - 256) >> 4) as u32;
        let distance = (1 << offset_bits) + stream.take(offset_bits)?;
        if distance > output.len() || len > size - output.len() {
            return Err("MS_XPRESS match outside the output block");
        }
        // A match may repeat its own output. Copy the initial period, then double it as needed.
        let start = output.len() - distance;
        let end = output.len() + len;
        while output.len() < end {
            let count = (output.len() - start).min(end - output.len());
            output.extend_from_within(start..start + count);
        }
    }
    let symbol = lookup[(stream.bits >> 17) as usize] as usize;
    if symbol != 256 {
        return Err("missing MS_XPRESS end marker");
    }
    stream.take(u32::from(lengths[symbol]))?;
    if stream.bits != 0 || !stream.rest.is_empty() {
        return Err("unexpected data after the MS_XPRESS end marker");
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_long_match() {
        // MS-XCA §3.2: abc, then a match at distance 3, length 297.
        let mut data = vec![0u8; TABLE_BYTES];
        data[48] = 0x30;
        data[49] = 0x23;
        data[128] = 0x02;
        data[143] = 0x20;
        data.extend([0xa8, 0xdc, 0, 0, 0xff, 0x26, 0x01]);
        assert_eq!(decompress(&data, 300).unwrap(), b"abc".repeat(100));
        for len in 0..data.len() {
            assert!(decompress(&data[..len], 300).is_err(), "accepted prefix of {len} bytes");
        }
        assert!(decompress(&data, 299).is_err());
        assert!(decompress(&data, usize::MAX).is_err());
    }

    #[test]
    fn literal_and_invalid_block() {
        let mut data = [0u8; TABLE_BYTES + 4];
        data[b'A' as usize / 2] = 0x10;
        data[128] = 1;
        data[257] = 0x40;
        assert_eq!(decompress(&data, 1).unwrap(), b"A");
        assert!(decompress(&data, 2).is_err());
        data[128] = 0;
        assert!(decompress(&data, 1).is_err());
    }

    #[test]
    fn real_tape_header() {
        // AdventureWorks2016.bak: 352 bytes at 0x1fc. Last 63 table bytes are zero.
        let mut data = vec![
            0x52, 0x76, 0x57, 0x00, 0x00, 0x00, 0x00, 0x07, 0x00, 0x06, 0x00, 0x60, 0x70, 0x07, 0x00, 0x70,
            0x07, 0x00, 0x70, 0x07, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x70, 0x00, 0x00,
            0x50, 0x00, 0x67, 0x00, 0x70, 0x00, 0x77, 0x00, 0x76, 0x67, 0x07, 0x00, 0x00, 0x00, 0x00, 0x07,
            0x07, 0x60, 0x70, 0x07, 0x70, 0x00, 0x00, 0x70, 0x00, 0x77, 0x07, 0x07, 0x00, 0x70, 0x00, 0x00,
            0x70, 0x00, 0x00, 0x70, 0x70, 0x00, 0x07, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x70, 0x70, 0x70, 0x07, 0x00, 0x00, 0x00, 0x70, 0x00, 0x00, 0x07,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x07, 0x00, 0x70, 0x00, 0x70, 0x07, 0x07, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x07, 0x70, 0x00, 0x70, 0x70, 0x00, 0x00, 0x60, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x05, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x77, 0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x70, 0x00, 0x00, 0x00, 0x07,
        ];
        data.resize(TABLE_BYTES, 0);
        data.extend([
            0xa7, 0xac, 0x08, 0x9d, 0x52, 0x86, 0x08, 0x32, 0x31, 0x5a, 0x0f, 0xa7, 0x11, 0x72, 0x1d, 0xe2,
            0x13, 0x8a, 0x7b, 0x73, 0x3d, 0xd2, 0xb4, 0x45, 0xb8, 0x93, 0x1b, 0xbd, 0x91, 0x22, 0xcd, 0x6c,
            0x99, 0xba, 0x80, 0x2f, 0x5c, 0xb4, 0x2c, 0x25, 0x5f, 0x95, 0x0f, 0x5e, 0x0a, 0x96, 0x45, 0x0e,
            0x56, 0x4a, 0xf7, 0xa3, 0xaa, 0x7b, 0x41, 0xac, 0x33, 0xef, 0xf4, 0x56, 0x73, 0xb6, 0xd6, 0x77,
            0x58, 0x2d, 0x3f, 0xf1, 0x31, 0x97, 0x66, 0x80, 0x06, 0x8f, 0xe0, 0x21, 0xbc, 0xf8, 0x9d, 0x3e,
            0x00, 0xbe, 0xf2, 0x67, 0x62, 0x73, 0xf1, 0x5b, 0x9c, 0x30, 0x0f, 0x00, 0x00, 0xff, 0x20, 0x03,
        ]);
        let tape = decompress(&data, 1024).unwrap();
        assert_eq!(&tape[..12], b"TAPE\0\0\x03\0\x8c\0\x0e\x01");
        assert_eq!(&tape[0x8c..0x90], b"RAID");
        assert!(tape[218..].iter().all(|&b| b == 0));
    }
}
