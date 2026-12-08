//! Pure-Rust build script that embeds `assets/icon.ico` into the Windows PE `.rsrc`
//! section (`RT_ICON` + `RT_GROUP_ICON`) as a standard Win32 `.res` file so `lld-link`
//! (including macOS/Linux `cargo-xwin` cross-builds) and MSVC `link.exe` embed the
//! application icon cleanly with zero external `rc.exe`/`llvm-rc`/`windres` tools.

use std::env;
use std::fs;
use std::path::PathBuf;

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;

fn write_res_entry(out: &mut Vec<u8>, type_id: u16, name_id: u16, data: &[u8]) {
    // Standard 32-byte Win32 RES header (numeric Type & Name IDs).
    out.extend_from_slice(&(data.len() as u32).to_le_bytes()); // DataSize
    out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize
    out.extend_from_slice(&0xFFFFu16.to_le_bytes()); // Type marker (ordinal)
    out.extend_from_slice(&type_id.to_le_bytes()); // Type ID
    out.extend_from_slice(&0xFFFFu16.to_le_bytes()); // Name marker (ordinal)
    out.extend_from_slice(&name_id.to_le_bytes()); // Name ID
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&0x1030u16.to_le_bytes()); // MemoryFlags (MOVEABLE | PURE | DISCARDABLE)
    out.extend_from_slice(&0x0409u16.to_le_bytes()); // LanguageId (en-US)
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    let pad = (4 - (data.len() % 4)) % 4;
    out.resize(out.len() + pad, 0);
}

fn build_icon_res(ico: &[u8]) -> Result<Vec<u8>, String> {
    if ico.len() < 6 {
        return Err("icon.ico header truncated".to_string());
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let ico_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if reserved != 0 || ico_type != 1 || count == 0 {
        return Err(format!(
            "invalid ICO header (reserved={reserved}, type={ico_type}, count={count})"
        ));
    }
    let dir_end = 6 + count * 16;
    if ico.len() < dir_end {
        return Err("icon.ico directory entries truncated".to_string());
    }

    let mut res = Vec::with_capacity(ico.len() + 512);
    // Mandatory 32-byte Win32 RES empty header identifying 32-bit binary .res format.
    res.extend_from_slice(&0u32.to_le_bytes()); // DataSize = 0
    res.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize = 32
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes());
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes());
    res.extend_from_slice(&[0u8; 16]);

    // Build GRPICONDIR (`RT_GROUP_ICON`, ID = 1) while emitting each `RT_ICON` image.
    let mut group = Vec::with_capacity(6 + count * 14);
    group.extend_from_slice(&0u16.to_le_bytes()); // idReserved
    group.extend_from_slice(&1u16.to_le_bytes()); // idType = 1 (icon)
    group.extend_from_slice(&(count as u16).to_le_bytes()); // idCount

    for i in 0..count {
        let entry_off = 6 + i * 16;
        let entry = &ico[entry_off..entry_off + 16];
        let bytes_in_res =
            u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let image_offset =
            u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        let image_end = image_offset
            .checked_add(bytes_in_res)
            .ok_or_else(|| "icon.ico entry offset overflow".to_string())?;
        if image_end > ico.len() {
            return Err(format!("icon.ico entry {} out of bounds", i + 1));
        }

        let icon_id = (i + 1) as u16;
        write_res_entry(&mut res, RT_ICON, icon_id, &ico[image_offset..image_end]);

        // GRPICONDIRENTRY = first 12 bytes of ICONDIRENTRY + u16 nID
        group.extend_from_slice(&entry[0..12]);
        group.extend_from_slice(&icon_id.to_le_bytes());
    }

    write_res_entry(&mut res, RT_GROUP_ICON, 1, &group);
    Ok(res)
}

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let ico_path = manifest_dir.join("assets").join("icon.ico");
    let ico_bytes = fs::read(&ico_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", ico_path.display()));
    let res_bytes = build_icon_res(&ico_bytes)
        .unwrap_or_else(|e| panic!("failed to build Win32 .res from icon.ico: {e}"));

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let res_path = out_dir.join("teamproxy-icon.res");
    fs::write(&res_path, res_bytes)
        .unwrap_or_else(|e| panic!("failed to write {}: {e}", res_path.display()));

    println!("cargo:rustc-link-arg-bin=teamproxy-gui={}", res_path.display());
}
