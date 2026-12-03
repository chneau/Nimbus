#[cfg(target_os = "windows")]
use std::time::Instant;

#[cfg(target_os = "windows")]
use nimbus_media::video::VideoDecoder;

#[cfg(target_os = "windows")]
fn split_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i);
            i += 3;
        } else {
            i += 1;
        }
    }
    starts
        .iter()
        .enumerate()
        .filter_map(|(index, start)| {
            let end = starts.get(index + 1).copied().unwrap_or(data.len());
            (end > start + 3).then_some(&data[start + 3..end])
        })
        .collect()
}

#[cfg(target_os = "windows")]
fn main() {
    let path = std::env::args().nth(1).expect("input path");
    let data = std::fs::read(path).expect("read input");
    let mut decoder = match VideoDecoder::new(1920, 1080, false) {
        Ok(decoder) => decoder,
        Err(error) => {
            println!("init failed: {error}");
            return;
        }
    };
    println!("backend={}", decoder.backend());
    let mut au = Vec::new();
    let mut frames = 0usize;
    let mut samples = 0usize;
    let start = Instant::now();
    for nal in split_nals(&data) {
        let kind = nal.first().copied().unwrap_or(0) & 0x1f;
        if (kind == 1 || kind == 5) && !au.is_empty() {
            samples += 1;
            match decoder.decode(&au, (samples * 16_667) as i64, kind == 5) {
                Ok(Some(_)) => frames += 1,
                Ok(None) => {}
                Err(error) => println!("decode failed: {error}"),
            }
            au.clear();
        }
        au.extend_from_slice(&[0, 0, 1]);
        au.extend_from_slice(nal);
    }
    if !au.is_empty() {
        samples += 1;
        match decoder.decode(&au, (samples * 16_667) as i64, false) {
            Ok(Some(_)) => frames += 1,
            Ok(None) => {}
            Err(error) => println!("decode failed: {error}"),
        }
    }
    println!(
        "samples={samples} frames={frames} elapsed_ms={:.1}",
        start.elapsed().as_secs_f64() * 1000.0
    );
}

#[cfg(not(target_os = "windows"))]
fn main() {}
