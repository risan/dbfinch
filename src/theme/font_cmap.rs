const PRIVATE_USE: std::ops::RangeInclusive<u32> = 0xE000..=0xF8FF;

/// Returns a copy of a TrueType font whose character map no longer maps the
/// private-use area, so another font (the icons) fills those code points.
/// Patches the `cmap` format 4 and 12 subtables in place; anything it cannot
/// read is left as it was.
pub fn strip_private_use(font: &[u8]) -> Vec<u8> {
    let mut data = font.to_vec();
    let _ = patch_cmap(&mut data);
    data
}

fn read_u16(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?))
}

fn read_u32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn write_u16(data: &mut [u8], at: usize, value: u16) {
    data[at..at + 2].copy_from_slice(&value.to_be_bytes());
}

fn write_u32(data: &mut [u8], at: usize, value: u32) {
    data[at..at + 4].copy_from_slice(&value.to_be_bytes());
}

fn patch_cmap(data: &mut [u8]) -> Option<()> {
    let tables = read_u16(data, 4)? as usize;
    let cmap = (0..tables).find_map(|i| {
        let record = 12 + 16 * i;
        (data.get(record..record + 4)? == b"cmap").then(|| read_u32(data, record + 8))?
    })? as usize;

    let mut seen = Vec::new();

    for i in 0..read_u16(data, cmap + 2)? as usize {
        let subtable = cmap + read_u32(data, cmap + 4 + 8 * i + 4)? as usize;

        if seen.contains(&subtable) {
            continue;
        }

        seen.push(subtable);

        match read_u16(data, subtable)? {
            4 => patch_format4(data, subtable),
            12 => patch_format12(data, subtable),
            _ => None,
        };
    }

    Some(())
}

fn patch_format4(data: &mut [u8], at: usize) -> Option<()> {
    let seg_x2 = read_u16(data, at + 6)? as usize;
    let ends = at + 14;
    let starts = ends + seg_x2 + 2;
    let range_offsets = starts + 2 * seg_x2;
    let (first, last) = (*PRIVATE_USE.start(), *PRIVATE_USE.end());

    for i in 0..seg_x2 / 2 {
        let start = read_u16(data, starts + 2 * i)? as u32;
        let end = read_u16(data, ends + 2 * i)? as u32;

        if start > end || end < first || start > last {
            continue;
        }

        if start >= first && end <= last {
            // Empty the segment: start past end. Sorting by both stays valid.
            write_u16(data, starts + 2 * i, (end + 1) as u16);
        } else if start < first {
            write_u16(data, ends + 2 * i, (first - 1) as u16);
        } else {
            let skip = last + 1 - start;
            let offset = read_u16(data, range_offsets + 2 * i)?;

            if offset != 0 {
                // The glyph index array is addressed from the start code.
                write_u16(data, range_offsets + 2 * i, offset + 2 * skip as u16);
            }

            write_u16(data, starts + 2 * i, (last + 1) as u16);
        }
    }

    Some(())
}

fn patch_format12(data: &mut [u8], at: usize) -> Option<()> {
    let groups = read_u32(data, at + 12)? as usize;
    let (first, last) = (*PRIVATE_USE.start(), *PRIVATE_USE.end());

    for i in 0..groups {
        let group = at + 16 + 12 * i;
        let start = read_u32(data, group)?;
        let end = read_u32(data, group + 4)?;

        if start > end || end < first || start > last {
            continue;
        }

        if start >= first && end <= last {
            write_u32(data, group, end + 1);
        } else if start < first {
            write_u32(data, group + 4, first - 1);
        } else {
            let glyph = read_u32(data, group + 8)?;
            write_u32(data, group, last + 1);
            write_u32(data, group + 8, glyph + (last + 1 - start));
        }
    }

    Some(())
}
