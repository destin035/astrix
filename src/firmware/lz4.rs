// Independent LZ4 blocks. The final five bytes are literals and the last
// match starts at least twelve bytes before the end, as required by LZ4.
pub(super) fn encode(input: &[u8], table: &mut [u32], out: &mut Vec<u8>) {
    table.fill(u32::MAX);
    out.clear();
    let mut anchor = 0;
    let mut i = 0;
    while i + 12 <= input.len() {
        let seq = u32::from_le_bytes(input[i..i + 4].try_into().unwrap());
        let h = (seq.wrapping_mul(2654435761) >> 16) as usize;
        let prev = std::mem::replace(&mut table[h], i as u32) as usize;
        if prev >= i || i - prev > 65535 || input[prev..prev + 4] != input[i..i + 4] {
            i += 1;
            continue;
        }
        let mut n = 4;
        while i + n < input.len() - 5 && input[prev + n] == input[i + n] {
            n += 1;
        }
        let lit = i - anchor;
        out.push(((lit.min(15) << 4) | (n - 4).min(15)) as u8);
        length(out, lit);
        out.extend_from_slice(&input[anchor..i]);
        out.extend_from_slice(&((i - prev) as u16).to_le_bytes());
        length(out, n - 4);
        i += n;
        anchor = i;
    }
    let n = input.len() - anchor;
    out.push((n.min(15) << 4) as u8);
    length(out, n);
    out.extend_from_slice(&input[anchor..]);
}
fn length(out: &mut Vec<u8>, n: usize) {
    if n >= 15 {
        let mut rem = n - 15;
        while rem >= 255 {
            out.push(255);
            rem -= 255;
        }
        out.push(rem as u8);
    }
}
fn get_len(n: usize, src: &mut &[u8]) -> Option<usize> {
    if n != 15 {
        return Some(n);
    }
    let mut n = n;
    loop {
        let (&v, rest) = src.split_first()?;
        *src = rest;
        n = n.checked_add(v as usize)?;
        if v != 255 {
            return Some(n);
        }
    }
}
pub(super) fn decode(mut src: &[u8], dst: &mut [u8]) -> Option<()> {
    let expected = dst.len();
    let mut pos = 0usize;
    loop {
        let (&token, rest) = src.split_first()?;
        src = rest;
        let n = get_len(usize::from(token >> 4), &mut src)?;
        let end = pos.checked_add(n)?;
        if end > expected || n > src.len() {
            return None;
        }
        dst.get_mut(pos..end)?.copy_from_slice(&src[..n]);
        src = &src[n..];
        pos = end;
        if src.is_empty() {
            return (pos == expected).then_some(());
        }
        let off = u16::from_le_bytes(src.get(..2)?.try_into().ok()?) as usize;
        src = &src[2..];
        if off == 0 || off > pos {
            return None;
        }
        let len = get_len(usize::from(token & 15), &mut src)?.checked_add(4)?;
        let end = pos.checked_add(len)?;
        if end > expected {
            return None;
        }
        {
            // Match may overlap. Each copied prefix can seed the next one.
            let mut done = 0;
            while done < len {
                let take = (off + done).min(len - done);
                dst.copy_within(pos - off..pos - off + take, pos + done);
                done += take;
            }
        }
        pos = end;
    }
}
