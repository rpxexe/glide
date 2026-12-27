//! Puts the icon into the program file, for the taskbar, the Start menu and Explorer.
//!
//! The toolchain has no resource compiler, so this writes the object file with the resources itself.

#[path = "src/icon.rs"]
mod icon;

const SIZES: [i32; 4] = [16, 32, 64, 128];
const RT_ICON: u32 = 3;
const RT_GROUP_ICON: u32 = 14;
const SUBFOLDER: u32 = 1 << 31;

fn words(values: &[u16]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn longs(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

/// A bitmap without file header, bottom row first, followed by an unused mask.
fn image(size: i32) -> Vec<u8> {
    let s = size as u32;
    let mask = s.div_ceil(32) * 4 * s;
    let mut data = longs(&[40, s, s * 2, 1 | 32 << 16, 0, s * s * 4 + mask, 0, 0, 0, 0]);
    for row in icon::pixels(size, icon::BLUE).chunks(size as usize).rev() {
        data.extend(longs(row));
    }
    data.resize(data.len() + mask as usize, 0);
    data
}

/// A resource folder. Entries are (id, offset), sorted by id.
fn folder(entries: &[(u32, u32)]) -> Vec<u8> {
    let mut data = longs(&[0, 0, 0, (entries.len() as u32) << 16]);
    entries.iter().for_each(|(id, offset)| data.extend(longs(&[*id, *offset])));
    data
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/icon.rs");
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    if std::env::var("CARGO_CFG_TARGET_OS").unwrap() != "windows" || arch != "x86_64" {
        return;
    }
    let mut files: Vec<Vec<u8>> = SIZES.iter().map(|s| image(*s)).collect();
    let mut group = words(&[0, 1, SIZES.len() as u16]);
    for (i, size) in SIZES.iter().enumerate() {
        group.extend([*size as u8, *size as u8, 0, 0]);
        group.extend(words(&[1, 32]));
        group.extend(longs(&[files[i].len() as u32]));
        group.extend(words(&[i as u16 + 1]));
    }
    files.push(group);

    // Folders: types, icons by id, groups by id, then one per file for its only language.
    let (count, icons) = (files.len() as u32, SIZES.len() as u32);
    let icons_at = 16 + 2 * 8;
    let groups_at = icons_at + 16 + icons * 8;
    let languages_at = groups_at + 16 + 8;
    let entries_at = languages_at + count * 24;
    let language = |file: u32| SUBFOLDER | (languages_at + file * 24);
    let mut section = folder(&[(RT_ICON, SUBFOLDER | icons_at), (RT_GROUP_ICON, SUBFOLDER | groups_at)]);
    section.extend(folder(&(0..icons).map(|i| (i + 1, language(i))).collect::<Vec<_>>()));
    section.extend(folder(&[(1, language(icons))]));
    for i in 0..count {
        section.extend(folder(&[(0x409, entries_at + i * 16)]));
    }
    let mut at = entries_at + count * 16;
    for file in &files {
        section.extend(longs(&[at, file.len() as u32, 0, 0]));
        at += (file.len() as u32).next_multiple_of(8);
    }
    for file in files {
        section.extend(&file);
        section.resize(section.len().next_multiple_of(8), 0);
    }

    // Object file: header, one section, its contents, relocations, one symbol, no long names.
    let length = section.len() as u32;
    let symbols_at = 60 + length + count * 10;
    let mut object = words(&[0x8664, 1]);
    object.extend(longs(&[0, symbols_at, 1, 0]));
    object.extend(b".rsrc\0\0\0");
    object.extend(longs(&[0, 0, length, 60, 60 + length, 0, count, 0x4040_0040]));
    object.extend(section);
    for i in 0..count {
        object.extend(longs(&[entries_at + i * 16, 0]));
        object.extend(words(&[3])); // relative to where the program is loaded
    }
    object.extend(b".rsrc\0\0\0");
    object.extend(longs(&[0]));
    object.extend(words(&[1, 0]));
    object.extend([3, 0]);
    object.extend(longs(&[4]));
    let path = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("icon.o");
    std::fs::write(&path, object).unwrap();
    println!("cargo:rustc-link-arg-bins={}", path.display());
}
