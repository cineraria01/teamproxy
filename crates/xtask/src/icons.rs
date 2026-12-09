//! Pure-Rust supersampled SDF icon renderer for TeamProxy:
//! generates PNG (1024/512/32), macOS `.icns`, and Windows `.ico` with zero external tools.

use anyhow::{Context, Result};
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::Path;

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn blend_over(dst: [f32; 4], src: [f32; 4]) -> [f32; 4] {
    let sa = src[3].clamp(0.0, 1.0);
    let da = dst[3].clamp(0.0, 1.0);
    let out_a = sa + da * (1.0 - sa);
    if out_a <= 1e-6 {
        return [0.0; 4];
    }
    [
        (src[0] * sa + dst[0] * da * (1.0 - sa)) / out_a,
        (src[1] * sa + dst[1] * da * (1.0 - sa)) / out_a,
        (src[2] * sa + dst[2] * da * (1.0 - sa)) / out_a,
        out_a,
    ]
}

/// Signed distance to a rounded box centered at (0,0) with half-extents (bx, by) and corner radius r.
fn sd_rounded_box(px: f32, py: f32, bx: f32, by: f32, r: f32) -> f32 {
    let qx = px.abs() - bx + r;
    let qy = py.abs() - by + r;
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let inside = qx.max(qy).min(0.0);
    outside + inside - r
}

/// Signed distance to line segment AB.
fn sd_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let h = ((pax * bax + pay * bay) / (bax * bax + bay * bay)).clamp(0.0, 1.0);
    let dx = pax - bax * h;
    let dy = pay - bay * h;
    (dx * dx + dy * dy).sqrt()
}

/// Signed distance to regular flat-top hexagon of radius r.
fn sd_hexagon(px: f32, py: f32, r: f32) -> f32 {
    let kx: f32 = -0.866_025_4;
    let ky: f32 = 0.5;
    let kz: f32 = 0.577_350_26;
    let mut x = px.abs();
    let mut y = py.abs();
    let dot = 2.0 * (kx * x + ky * y).min(0.0);
    x -= dot * kx;
    y -= dot * ky;
    let clamped_x = x.clamp(-kz * r, kz * r);
    let dx = x - clamped_x;
    let dy = y - r;
    (dx * dx + dy * dy).sqrt() * (dy).signum()
}

/// Evaluate one normalized sample `(u, v)` in `[-1, 1] x [-1, 1]`.
fn sample_icon(u: f32, v: f32, compact_tray: bool) -> [f32; 4] {
    // 1. Rounded squircle card background
    let pad = if compact_tray { 0.06 } else { 0.09 };
    let half = 1.0 - pad;
    let radius = if compact_tray { 0.34 } else { 0.42 };
    let d_bg = sd_rounded_box(u, v, half, half, radius);
    let bg_alpha = 1.0 - smoothstep(-0.012, 0.012, d_bg);
    if bg_alpha <= 0.001 {
        return [0.0; 4];
    }

    // Rich dark slate diagonal gradient + subtle cyan-emerald glow
    let diag = ((u + v) * 0.5 + 1.0) * 0.5;
    let mut col = [
        lerp(13.0 / 255.0, 26.0 / 255.0, diag),
        lerp(20.0 / 255.0, 38.0 / 255.0, diag),
        lerp(36.0 / 255.0, 62.0 / 255.0, diag),
        bg_alpha,
    ];

    // Subtle radial teal glow behind central proxy hub
    let hub_dist = ((u - 0.04).powi(2) + v.powi(2)).sqrt();
    let glow = (1.0 - smoothstep(0.0, 0.85, hub_dist)) * 0.28 * bg_alpha;
    col = blend_over(col, [16.0 / 255.0, 185.0 / 255.0, 155.0 / 255.0, glow]);

    // Inner rim highlight
    let rim = (1.0 - smoothstep(0.0, 0.025, (d_bg + 0.022).abs())) * 0.35 * bg_alpha;
    col = blend_over(
        col,
        [
            lerp(56.0 / 255.0, 16.0 / 255.0, diag),
            lerp(189.0 / 255.0, 185.0 / 255.0, diag),
            lerp(248.0 / 255.0, 129.0 / 255.0, diag),
            rim,
        ],
    );

    // 2. Routing paths: 3 left pool nodes -> central hub -> right output node
    let hub = (0.06_f32, 0.0_f32);
    let left_nodes = [
        (-0.46_f32, -0.34_f32, [16.0 / 255.0, 185.0 / 255.0, 129.0 / 255.0]), // emerald
        (-0.52_f32, 0.0_f32, [56.0 / 255.0, 189.0 / 255.0, 248.0 / 255.0]),   // sky cyan
        (-0.46_f32, 0.34_f32, [129.0 / 255.0, 140.0 / 255.0, 248.0 / 255.0]), // indigo
    ];
    let right_node = (0.54_f32, 0.0_f32);
    let line_w = if compact_tray { 0.068 } else { 0.052 };

    for &(lx, ly, rgb) in &left_nodes {
        let d = sd_segment(u, v, lx, ly, hub.0, hub.1) - line_w;
        let a = (1.0 - smoothstep(-0.012, 0.012, d)) * 0.85 * bg_alpha;
        if a > 0.001 {
            col = blend_over(col, [rgb[0], rgb[1], rgb[2], a]);
        }
    }

    // Output beam (hub -> right client)
    let d_out = sd_segment(u, v, hub.0, hub.1, right_node.0, right_node.1) - (line_w * 1.15);
    let a_out = (1.0 - smoothstep(-0.012, 0.012, d_out)) * 0.96 * bg_alpha;
    if a_out > 0.001 {
        let t = ((u - hub.0) / (right_node.0 - hub.0)).clamp(0.0, 1.0);
        col = blend_over(
            col,
            [
                lerp(16.0 / 255.0, 56.0 / 255.0, t),
                lerp(185.0 / 255.0, 224.0 / 255.0, t),
                lerp(129.0 / 255.0, 248.0 / 255.0, t),
                a_out,
            ],
        );
    }

    // 3. Left pool node dots
    let dot_r = if compact_tray { 0.13 } else { 0.115 };
    for &(lx, ly, rgb) in &left_nodes {
        let d = ((u - lx).powi(2) + (v - ly).powi(2)).sqrt() - dot_r;
        let a = (1.0 - smoothstep(-0.012, 0.012, d)) * bg_alpha;
        if a > 0.001 {
            col = blend_over(col, [rgb[0], rgb[1], rgb[2], a]);
        }
        // Bright inner specular dot
        let d_in = ((u - lx).powi(2) + (v - ly).powi(2)).sqrt() - dot_r * 0.44;
        let a_in = (1.0 - smoothstep(-0.012, 0.012, d_in)) * 0.9 * bg_alpha;
        if a_in > 0.001 {
            col = blend_over(col, [0.97, 0.99, 1.0, a_in]);
        }
    }

    // 4. Right output chevron/node
    let r_dot = if compact_tray { 0.145 } else { 0.13 };
    let d_r = ((u - right_node.0).powi(2) + (v - right_node.1).powi(2)).sqrt() - r_dot;
    let a_r = (1.0 - smoothstep(-0.012, 0.012, d_r)) * bg_alpha;
    if a_r > 0.001 {
        col = blend_over(col, [56.0 / 255.0, 224.0 / 255.0, 248.0 / 255.0, a_r]);
    }
    let d_r_in = ((u - right_node.0).powi(2) + (v - right_node.1).powi(2)).sqrt() - r_dot * 0.48;
    let a_r_in = (1.0 - smoothstep(-0.012, 0.012, d_r_in)) * bg_alpha;
    if a_r_in > 0.001 {
        col = blend_over(col, [1.0, 1.0, 1.0, a_r_in]);
    }

    // 5. Central glowing hexagonal proxy hub
    let hex_r = if compact_tray { 0.25 } else { 0.235 };
    let d_hex = sd_hexagon(u - hub.0, v - hub.1, hex_r);
    let a_hex = (1.0 - smoothstep(-0.012, 0.012, d_hex)) * bg_alpha;
    if a_hex > 0.001 {
        let t = ((v + hex_r) / (2.0 * hex_r)).clamp(0.0, 1.0);
        col = blend_over(
            col,
            [
                lerp(52.0 / 255.0, 6.0 / 255.0, t),
                lerp(211.0 / 255.0, 182.0 / 255.0, t),
                lerp(153.0 / 255.0, 212.0 / 255.0, t),
                a_hex,
            ],
        );
    }
    // Crisp dark cutout + white center core inside hexagon
    let d_hex_in = sd_hexagon(u - hub.0, v - hub.1, hex_r * 0.56);
    let a_hex_in = (1.0 - smoothstep(-0.012, 0.012, d_hex_in)) * bg_alpha;
    if a_hex_in > 0.001 {
        col = blend_over(col, [15.0 / 255.0, 23.0 / 255.0, 42.0 / 255.0, a_hex_in]);
    }
    let d_core = ((u - hub.0).powi(2) + (v - hub.1).powi(2)).sqrt() - hex_r * 0.25;
    let a_core = (1.0 - smoothstep(-0.012, 0.012, d_core)) * bg_alpha;
    if a_core > 0.001 {
        col = blend_over(col, [248.0 / 255.0, 250.0 / 255.0, 252.0 / 255.0, a_core]);
    }

    col
}

/// Render an RGBA8 buffer of `size x size` using 4x4 supersampling.
pub fn render_rgba(size: u32, compact_tray: bool) -> Vec<u8> {
    let mut out = vec![0u8; (size * size * 4) as usize];
    let inv = 1.0 / size as f32;
    let ss = if size <= 64 { 4 } else { 2 };
    let ss_inv = 1.0 / ss as f32;
    let weight = 1.0 / (ss * ss) as f32;

    for y in 0..size {
        for x in 0..size {
            let mut acc = [0.0_f32; 4];
            for sy in 0..ss {
                for sx in 0..ss {
                    let fx = (x as f32 + (sx as f32 + 0.5) * ss_inv) * inv * 2.0 - 1.0;
                    let fy = (y as f32 + (sy as f32 + 0.5) * ss_inv) * inv * 2.0 - 1.0;
                    let s = sample_icon(fx, fy, compact_tray);
                    // Premultiply for accurate alpha averaging
                    acc[0] += s[0] * s[3] * weight;
                    acc[1] += s[1] * s[3] * weight;
                    acc[2] += s[2] * s[3] * weight;
                    acc[3] += s[3] * weight;
                }
            }
            let idx = ((y * size + x) * 4) as usize;
            let a = acc[3].clamp(0.0, 1.0);
            if a > 1e-5 {
                out[idx] = ((acc[0] / a).clamp(0.0, 1.0) * 255.0).round() as u8;
                out[idx + 1] = ((acc[1] / a).clamp(0.0, 1.0) * 255.0).round() as u8;
                out[idx + 2] = ((acc[2] / a).clamp(0.0, 1.0) * 255.0).round() as u8;
                out[idx + 3] = (a * 255.0).round() as u8;
            }
        }
    }
    out
}

pub fn encode_png_bytes(size: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut buf, size, size);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(rgba)?;
    }
    Ok(buf)
}

fn write_png_file(path: &Path, size: u32, rgba: &[u8]) -> Result<()> {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p)?;
    }
    let file = File::create(path).with_context(|| format!("failed to create {}", path.display()))?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), size, size);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(rgba)?;
    Ok(())
}

/// Pure-Rust Apple `.icns` container writer (PNG chunks: ic07=128, ic08=256, ic09=512, ic10=1024).
fn write_icns_file(path: &Path, entries: &[([u8; 4], Vec<u8>)]) -> Result<()> {
    let total_len: u32 = 8 + entries.iter().map(|(_, d)| 8 + d.len() as u32).sum::<u32>();
    let mut out = Vec::with_capacity(total_len as usize);
    out.extend_from_slice(b"icns");
    out.extend_from_slice(&total_len.to_be_bytes());
    for (tag, data) in entries {
        let chunk_len = 8 + data.len() as u32;
        out.extend_from_slice(tag);
        out.extend_from_slice(&chunk_len.to_be_bytes());
        out.extend_from_slice(data);
    }
    if let Some(p) = path.parent() {
        fs::create_dir_all(p)?;
    }
    fs::write(path, out)?;
    Ok(())
}

/// Pure-Rust Windows `.ico` container writer using embedded PNG frames (16, 32, 64, 256).
fn write_ico_file(path: &Path, entries: &[(u32, Vec<u8>)]) -> Result<()> {
    let count = entries.len() as u16;
    let mut out = Vec::new();
    // ICONDIR header: reserved=0, type=1 (ICO), count
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());

    let mut offset: u32 = 6 + (entries.len() as u32) * 16;
    for (size, data) in entries {
        let dim = if *size >= 256 { 0u8 } else { *size as u8 };
        out.push(dim); // width
        out.push(dim); // height
        out.push(0);   // color palette
        out.push(0);   // reserved
        out.extend_from_slice(&1u16.to_le_bytes());  // color planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += data.len() as u32;
    }
    for (_, data) in entries {
        out.extend_from_slice(data);
    }
    if let Some(p) = path.parent() {
        fs::create_dir_all(p)?;
    }
    fs::write(path, out)?;
    Ok(())
}

/// File names [`generate_all_icons`] writes into the assets dir (the packager's required set is
/// built from these, so the two can never drift apart).
pub const MASTER_PNG: &str = "icon-1024.png";
pub const WINDOW_PNG: &str = "icon.png";
pub const TRAY_PNG: &str = "tray-icon.png";
pub const APP_ICNS: &str = "AppIcon.icns";
pub const WINDOWS_ICO: &str = "icon.ico";

pub fn generate_all_icons(assets_dir: &Path) -> Result<()> {
    fs::create_dir_all(assets_dir)?;

    let rgba_1024 = render_rgba(1024, false);
    let rgba_512 = render_rgba(512, false);
    let rgba_256 = render_rgba(256, false);
    let rgba_128 = render_rgba(128, false);
    let rgba_64 = render_rgba(64, false);
    let rgba_32 = render_rgba(32, true);
    let rgba_16 = render_rgba(16, true);

    write_png_file(&assets_dir.join(MASTER_PNG), 1024, &rgba_1024)?;
    write_png_file(&assets_dir.join(WINDOW_PNG), 512, &rgba_512)?;
    write_png_file(&assets_dir.join(TRAY_PNG), 32, &rgba_32)?;

    let icns_entries = vec![
        (*b"ic07", encode_png_bytes(128, &rgba_128)?),
        (*b"ic08", encode_png_bytes(256, &rgba_256)?),
        (*b"ic09", encode_png_bytes(512, &rgba_512)?),
        (*b"ic10", encode_png_bytes(1024, &rgba_1024)?),
    ];
    write_icns_file(&assets_dir.join(APP_ICNS), &icns_entries)?;

    let ico_entries = vec![
        (16, encode_png_bytes(16, &rgba_16)?),
        (32, encode_png_bytes(32, &rgba_32)?),
        (64, encode_png_bytes(64, &rgba_64)?),
        (256, encode_png_bytes(256, &rgba_256)?),
    ];
    write_ico_file(&assets_dir.join(WINDOWS_ICO), &ico_entries)?;

    println!(
        "[xtask] 아이콘 생성 완료: {}",
        assets_dir.display()
    );
    Ok(())
}
