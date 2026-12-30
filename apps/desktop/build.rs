//! Puts the icon into the Windows program, for the taskbar and the file list.
//! A resource file is a list of records, so no resource compiler is needed.
use std::{env, fs, path::Path};

const ICON: &str = "../../assets/app.ico";

fn record(out: &mut Vec<u8>, kind: u16, name: u16, data: &[u8]) {
    let mut head = Vec::new();
    for half in [0xffff, kind, 0xffff, name] {
        head.extend(half.to_le_bytes());
    }
    head.extend([0; 4]); // Version of the data
    head.extend(0x1030u16.to_le_bytes()); // Movable, pure, discardable
    head.extend([0; 10]); // Language, version, characteristics
    out.extend((data.len() as u32).to_le_bytes());
    out.extend((head.len() as u32 + 8).to_le_bytes());
    out.extend(head);
    out.extend(data);
    out.resize(out.len().next_multiple_of(4), 0);
}

fn main() {
    println!("cargo::rerun-if-changed={ICON}");
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }
    let ico = fs::read(ICON).expect("icon");
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    let mut out = Vec::new();
    record(&mut out, 0, 0, &[]);
    let mut group = ico[..6].to_vec();
    for n in 0..count {
        let entry = &ico[6 + 16 * n..][..16];
        let at = |i: usize| u32::from_le_bytes(entry[i..i + 4].try_into().unwrap()) as usize;
        record(&mut out, 3, n as u16 + 1, &ico[at(12)..][..at(8)]);
        group.extend(&entry[..12]);
        group.extend((n as u16 + 1).to_le_bytes());
    }
    record(&mut out, 14, 1, &group);
    let file = Path::new(&env::var("OUT_DIR").unwrap()).join("app.res");
    fs::write(&file, out).expect("resource file");
    println!("cargo::rustc-link-arg-bins={}", file.display());
}
