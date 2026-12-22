//! Unwraps FLAC from the fragmented MP4 that Tidal's DASH manifests deliver, without re-encoding.
//!
//! A fragmented MP4 leaves the usual duration field at 0, so the player and the tag reader see a
//! song with no length: its position stays at 0:00 and it can't be seeked. The segments hold
//! whole FLAC frames and the header holds the original STREAMINFO, so native FLAC is just those
//! put back together.

use anyhow::{Context, Result, bail};

/// `(type, payload)` of each box in `data`.
fn boxes(mut data: &[u8]) -> Result<Vec<([u8; 4], &[u8])>> {
    let mut found = Vec::new();
    while !data.is_empty() {
        let head = data.get(..8).context("MP4 box is cut short")?;
        let kind: [u8; 4] = head[4..8].try_into().unwrap();
        let (header, size) = match u32::from_be_bytes(head[..4].try_into().unwrap()) {
            0 => (8, data.len()),
            1 => {
                let large = data.get(8..16).context("MP4 box is cut short")?;
                (16, usize::try_from(u64::from_be_bytes(large.try_into().unwrap()))?)
            }
            n => (8, n as usize),
        };
        if size < header || size > data.len() {
            bail!("MP4 box has a wrong size");
        }
        found.push((kind, &data[header..size]));
        data = &data[size..];
    }
    Ok(found)
}

/// The payload of the first box at `path`, each type inside the one before.
fn find<'a>(mut data: &'a [u8], path: &[&[u8; 4]]) -> Result<&'a [u8]> {
    for want in path {
        data = boxes(data)?
            .into_iter()
            .find(|(kind, _)| kind == *want)
            .map(|(_, payload)| payload)
            .with_context(|| format!("MP4 has no {} box", String::from_utf8_lossy(*want)))?;
    }
    Ok(data)
}

/// The start of a native FLAC file (`fLaC` + STREAMINFO) for the stream an init segment describes.
pub fn flac_header(init: &[u8]) -> Result<Vec<u8>> {
    let moov = find(init, &[b"moov"])?;
    let stsd = find(moov, &[b"trak", b"mdia", b"minf", b"stbl", b"stsd"])?;
    // Version/flags and entry count, then the entries; an audio entry has 28 bytes of fields
    // before its own boxes.
    let entry = find(stsd.get(8..).context("MP4 stsd box is cut short")?, &[b"fLaC"]).context("the stream isn't FLAC")?;
    let dfla = find(entry.get(28..).context("MP4 fLaC box is cut short")?, &[b"dfLa"])?;
    // Version/flags, then FLAC metadata blocks, STREAMINFO (type 0, 34 bytes) always first.
    let block = dfla.get(4..42).context("MP4 dfLa box is cut short")?;
    if block[0] & 0x7f != 0 || block[1..4] != [0, 0, 34] {
        bail!("MP4 dfLa box doesn't start with STREAMINFO");
    }
    let mut info: [u8; 34] = block[4..].try_into().unwrap();

    // 20 bits rate, 3 channels, 5 bit depth, 36 total samples. Without the total, the file would
    // have no length either.
    const TOTAL: u64 = (1 << 36) - 1;
    let packed = u64::from_be_bytes(info[10..18].try_into().unwrap());
    if packed & TOTAL == 0 {
        let samples = fragment_samples(moov, packed >> 44).context("the stream doesn't say how long it is")?;
        info[10..18].copy_from_slice(&(packed | (samples & TOTAL)).to_be_bytes());
    }

    let mut out = b"fLaC".to_vec();
    out.extend([0x80, 0, 0, 34]); // STREAMINFO, the last metadata block
    out.extend(info);
    Ok(out)
}

/// The length from the movie's fragment header (`mehd`), in samples at `rate`.
fn fragment_samples(moov: &[u8], rate: u64) -> Option<u64> {
    let be32 = |b: &[u8], at: usize| Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().unwrap()) as u64);
    let be64 = |b: &[u8], at: usize| Some(u64::from_be_bytes(b.get(at..at + 8)?.try_into().unwrap()));
    let mvhd = find(moov, &[b"mvhd"]).ok()?;
    let timescale = be32(mvhd, if *mvhd.first()? == 1 { 20 } else { 12 })?;
    let mehd = find(moov, &[b"mvex", b"mehd"]).ok()?;
    let duration = if *mehd.first()? == 1 { be64(mehd, 4)? } else { be32(mehd, 4)? };
    let samples = (duration as u128 * rate as u128).checked_div(timescale as u128)?;
    u64::try_from(samples).ok().filter(|&n| n > 0)
}

/// The FLAC frames in a media segment, in order.
pub fn flac_frames(segment: &[u8]) -> Result<Vec<&[u8]>> {
    let frames: Vec<&[u8]> = boxes(segment)?.into_iter().filter(|(kind, _)| kind == b"mdat").map(|(_, payload)| payload).collect();
    if frames.is_empty() {
        bail!("the segment has no audio");
    }
    // Every FLAC frame starts with a 15-bit sync code.
    if !frames.iter().all(|f| f.len() > 2 && f[0] == 0xff && f[1] & 0xfe == 0xf8) {
        bail!("the segment isn't FLAC");
    }
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut b = (payload.len() as u32 + 8).to_be_bytes().to_vec();
        b.extend(kind);
        b.extend(payload);
        b
    }

    /// An init segment for 10 s of 44.1 kHz stereo 16-bit, shaped like Tidal's: every duration 0
    /// but `mehd`'s (in a movie timescale of 1000).
    fn init(codec: &[u8; 4], total_samples: u64) -> Vec<u8> {
        let packed: u64 = (44100 << 44) | (1 << 41) | (15 << 36) | total_samples;
        let mut dfla = vec![0, 0, 0, 0, 0x80, 0, 0, 34, 0x10, 0, 0x10, 0, 0, 0, 0, 0, 0, 0];
        dfla.extend(packed.to_be_bytes());
        dfla.extend([7; 16]);
        let mut entry = vec![0; 28];
        entry.extend(mp4_box(b"dfLa", &dfla));
        let mut stsd = vec![0, 0, 0, 0, 0, 0, 0, 1];
        stsd.extend(mp4_box(codec, &entry));
        let trak = [b"stsd", b"stbl", b"minf", b"mdia", b"trak"].into_iter().fold(stsd, |inner, kind| mp4_box(kind, &inner));

        let mut mvhd = vec![0; 100];
        mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
        let mut mehd = vec![0; 4];
        mehd.extend(10_000u32.to_be_bytes());
        let moov = [mp4_box(b"mvhd", &mvhd), trak, mp4_box(b"mvex", &mp4_box(b"mehd", &mehd))].concat();
        [mp4_box(b"ftyp", b"iso8\0\0\0\0"), mp4_box(b"moov", &moov)].concat()
    }

    fn total(header: &[u8]) -> u64 {
        u64::from_be_bytes(header[18..26].try_into().unwrap()) & ((1 << 36) - 1)
    }

    #[test]
    fn header_keeps_streaminfo() {
        let h = flac_header(&init(b"fLaC", 441_123)).unwrap();
        assert_eq!(h.len(), 42);
        assert_eq!(&h[..8], b"fLaC\x80\0\0\x22");
        assert_eq!(total(&h), 441_123);
        assert_eq!(&h[26..], &[7; 16]);
    }

    #[test]
    fn missing_length_comes_from_the_fragment_header() {
        assert_eq!(total(&flac_header(&init(b"fLaC", 0)).unwrap()), 441_000);
    }

    #[test]
    fn frames_come_from_every_mdat() {
        let (a, b) = ([0xff, 0xf8, 1, 2], [0xff, 0xf9, 3]);
        let seg = [mp4_box(b"moof", &[0; 20]), mp4_box(b"mdat", &a), mp4_box(b"moof", &[0; 20]), mp4_box(b"mdat", &b)].concat();
        assert_eq!(flac_frames(&seg).unwrap(), vec![&a[..], &b[..]]);
    }

    #[test]
    fn refuses_what_isnt_flac() {
        assert!(flac_header(&init(b"mp4a", 1)).is_err());
        assert!(flac_header(b"<html>").is_err());
        assert!(flac_frames(&mp4_box(b"mdat", &[0x21, 0x10, 5])).is_err());
        assert!(flac_frames(&mp4_box(b"moof", &[0; 20])).is_err());
        let cut = mp4_box(b"mdat", &[0xff, 0xf8, 1, 2]);
        assert!(flac_frames(&cut[..10]).is_err());
    }
}
