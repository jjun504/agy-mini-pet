use crate::config::home_dir;
use image::imageops::FilterType;
use image::GenericImageView;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_FRAME_WIDTH: u32 = 192;
pub const DEFAULT_FRAME_HEIGHT: u32 = 208;
pub const DEFAULT_GRID_COLUMNS: u32 = 8;
pub const DEFAULT_GRID_ROWS: u32 = 9;
pub const SPRITE_V2_GRID_ROWS: u32 = 11;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PetManifest {
    pub id: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default = "default_frame_width")]
    pub frame_width: u32,
    #[serde(default = "default_frame_height")]
    pub frame_height: u32,
    #[serde(default = "default_grid_columns")]
    pub grid_columns: u32,
    #[serde(default)]
    pub grid_rows: Option<u32>,
    #[serde(default)]
    pub sprite_version_number: Option<u32>,
    #[serde(default)]
    pub spritesheet_path: Option<String>,
}

fn default_frame_width() -> u32 {
    DEFAULT_FRAME_WIDTH
}
fn default_frame_height() -> u32 {
    DEFAULT_FRAME_HEIGHT
}
fn default_grid_columns() -> u32 {
    DEFAULT_GRID_COLUMNS
}

impl PetManifest {
    pub fn resolved_grid_rows(&self) -> u32 {
        self.grid_rows.unwrap_or_else(|| {
            if self.sprite_version_number == Some(2) {
                SPRITE_V2_GRID_ROWS
            } else {
                DEFAULT_GRID_ROWS
            }
        })
    }

    pub fn label(&self) -> &str {
        if self.display_name.trim().is_empty() {
            &self.id
        } else {
            &self.display_name
        }
    }
}

#[derive(Debug, Clone)]
pub struct DiscoveredPet {
    pub id: String,
    pub display_name: String,
    pub manifest: PetManifest,
    pub sprite_path: PathBuf,
}

/// 已解码并缩放到当前倍率的预乘 BGRA 帧表
pub struct LoadedPetSheet {
    pub info: DiscoveredPet,
    pub frame_width: u32,
    pub frame_height: u32,
    pub grid_columns: u32,
    pub grid_rows: u32,
    /// frames[row * grid_columns + col] = premultiplied BGRA bytes (len = frame_width * frame_height * 4)
    frames: Vec<Vec<u8>>,
}

impl LoadedPetSheet {
    pub fn frame_bgra(&self, row: u32, col: u32) -> &[u8] {
        let r = row.min(self.grid_rows.saturating_sub(1));
        let c = col.min(self.grid_columns.saturating_sub(1));
        let idx = (r * self.grid_columns + c) as usize;
        &self.frames[idx]
    }
}

pub fn pet_search_dirs() -> Vec<PathBuf> {
    let home = home_dir();
    let mut dirs = vec![
        home.join(".codex").join("pets"),
        home.join(".gemini")
            .join("config")
            .join("plugins")
            .join("agy-mini-pet")
            .join("pets"),
    ];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            dirs.push(parent.join("pets"));
            if let Some(grand) = parent.parent() {
                dirs.push(grand.join("pets"));
            }
        }
    }
    dirs
}

pub fn discover_pets() -> Vec<DiscoveredPet> {
    let mut map: BTreeMap<String, DiscoveredPet> = BTreeMap::new();
    for root in pet_search_dirs() {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            if let Some(pet) = load_pet_entry(&dir) {
                map.entry(pet.id.clone()).or_insert(pet);
            }
        }
    }
    map.into_values().collect()
}

fn load_pet_entry(dir: &Path) -> Option<DiscoveredPet> {
    let manifest_path = dir.join("pet.json");
    let raw = fs::read_to_string(&manifest_path).ok()?;
    let manifest: PetManifest = serde_json::from_str(&raw).ok()?;

    let sprite_path = manifest
        .spritesheet_path
        .as_deref()
        .map(|rel| dir.join(rel))
        .filter(|p| p.is_file())
        .or_else(|| {
            let webp = dir.join("spritesheet.webp");
            webp.is_file().then_some(webp)
        })
        .or_else(|| {
            let png = dir.join("spritesheet.png");
            png.is_file().then_some(png)
        })?;

    let id = if manifest.id.trim().is_empty() {
        dir.file_name()?.to_string_lossy().into_owned()
    } else {
        manifest.id.clone()
    };
    let display_name = manifest.label().to_string();

    Some(DiscoveredPet {
        id,
        display_name,
        manifest,
        sprite_path,
    })
}

pub fn load_pet_sheet(pet: &DiscoveredPet, scale: f32) -> Result<LoadedPetSheet, String> {
    let img = image::open(&pet.sprite_path)
        .map_err(|e| format!("无法解码精灵图 {}: {e}", pet.sprite_path.display()))?;

    let (img_w, img_h) = img.dimensions();
    let cols = pet.manifest.grid_columns.max(1);
    let rows = pet.manifest.resolved_grid_rows().max(1);

    // 兼容实际图集尺寸与默认格子宽高
    let cell_w = if img_w >= cols { img_w / cols } else { pet.manifest.frame_width.max(1) };
    let cell_h = if img_h >= rows { img_h / rows } else { pet.manifest.frame_height.max(1) };

    let clamped_scale = scale.clamp(0.25, 3.0);
    let dst_w = ((cell_w as f32) * clamped_scale).round().max(32.0) as u32;
    let dst_h = ((cell_h as f32) * clamped_scale).round().max(32.0) as u32;

    let mut frames = Vec::with_capacity((rows * cols) as usize);
    for r in 0..rows {
        for c in 0..cols {
            let sub = img.crop_imm(c * cell_w, r * cell_h, cell_w, cell_h);
            let resized = if dst_w == cell_w && dst_h == cell_h {
                sub.to_rgba8()
            } else {
                sub.resize_exact(dst_w, dst_h, FilterType::Lanczos3)
                    .to_rgba8()
            };

            // 转换为 Win32 UpdateLayeredWindow 所需的预乘 BGRA
            let mut bgra = Vec::with_capacity((dst_w * dst_h * 4) as usize);
            for px in resized.pixels() {
                let [r_ch, g_ch, b_ch, a_ch] = px.0;
                let a = a_ch as u32;
                bgra.push(((b_ch as u32 * a + 127) / 255) as u8);
                bgra.push(((g_ch as u32 * a + 127) / 255) as u8);
                bgra.push(((r_ch as u32 * a + 127) / 255) as u8);
                bgra.push(a_ch);
            }
            frames.push(bgra);
        }
    }

    Ok(LoadedPetSheet {
        info: pet.clone(),
        frame_width: dst_w,
        frame_height: dst_h,
        grid_columns: cols,
        grid_rows: rows,
        frames,
    })
}

/// 生成侧栏预览用的单帧 PNG 缩略图（仅裁取第 0 帧并缩放到 128x138，约 10KB）
pub fn generate_pet_thumb_png(pet: &DiscoveredPet) -> Option<Vec<u8>> {
    let img = image::open(&pet.sprite_path).ok()?;
    let (img_w, img_h) = img.dimensions();
    let cols = pet.manifest.grid_columns.max(1);
    let rows = pet.manifest.resolved_grid_rows().max(1);
    let cell_w = if img_w >= cols {
        img_w / cols
    } else {
        pet.manifest.frame_width.max(1)
    };
    let cell_h = if img_h >= rows {
        img_h / rows
    } else {
        pet.manifest.frame_height.max(1)
    };
    let sub = img.crop_imm(0, 0, cell_w, cell_h);
    let thumb = sub.resize(128, 138, FilterType::Lanczos3);
    let mut out = std::io::Cursor::new(Vec::new());
    thumb.write_to(&mut out, image::ImageFormat::Png).ok()?;
    Some(out.into_inner())
}
