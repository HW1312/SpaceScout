use crate::format;
use crate::tree::{Node, Tree};
use eframe::egui::Color32;
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Category {
    Video,
    Image,
    Audio,
    Archive,
    Program,
    Document,
    Code,
    Data,
    System,
    Other,
}

impl Category {
    pub const ALL: [Category; 10] = [
        Category::Video,
        Category::Image,
        Category::Audio,
        Category::Archive,
        Category::Program,
        Category::Document,
        Category::Code,
        Category::Data,
        Category::System,
        Category::Other,
    ];

    pub fn of_name(name: &str) -> Category {
        match name.rsplit_once('.') {
            Some((stem, ext)) if !stem.is_empty() && ext.len() <= 8 => {
                Self::of_ext(&ext.to_ascii_lowercase())
            }
            _ => Category::Other,
        }
    }

    pub fn of_ext(ext: &str) -> Category {
        match ext {
            "mp4" | "mkv" | "avi" | "mov" | "wmv" | "webm" | "m4v" | "flv" | "mpg" | "mpeg"
            | "m2ts" | "mts" | "3gp" | "vob" => Category::Video,
            "jpg" | "jpeg" | "png" | "gif" | "bmp" | "tif" | "tiff" | "webp" | "heic" | "heif"
            | "raw" | "cr2" | "cr3" | "nef" | "arw" | "dng" | "psd" | "svg" | "ico" | "avif" => {
                Category::Image
            }
            "mp3" | "wav" | "flac" | "aac" | "ogg" | "m4a" | "wma" | "opus" | "aiff" | "mid" => {
                Category::Audio
            }
            "zip" | "rar" | "7z" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "iso" | "img"
            | "cab" => Category::Archive,
            "exe" | "dll" | "msi" | "msix" | "appx" | "so" | "node" | "jar" | "apk" | "ocx" => {
                Category::Program
            }
            "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "txt"
            | "rtf" | "md" | "csv" | "epub" => Category::Document,
            "rs" | "c" | "cpp" | "h" | "hpp" | "cs" | "js" | "ts" | "tsx" | "jsx" | "py"
            | "java" | "go" | "rb" | "php" | "html" | "css" | "json" | "xml" | "yml" | "yaml"
            | "toml" | "lua" | "luau" | "sh" | "ps1" | "bat" | "pdb" | "rlib" | "o" | "obj"
            | "lib" => Category::Code,
            "db" | "sqlite" | "mdb" | "vhd" | "vhdx" | "vmdk" | "qcow2" | "bak" | "log" | "dat"
            | "bin" | "pak" | "ldb" | "pst" | "ost" | "cache" | "blob" => Category::Data,
            "sys" | "etl" | "evtx" | "mui" | "cat" | "manifest" | "tmp" | "dmp" | "msp" => {
                Category::System
            }
            _ => Category::Other,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Category::Video => "Video",
            Category::Image => "Bilder",
            Category::Audio => "Audio",
            Category::Archive => "Archive & Images",
            Category::Program => "Programme",
            Category::Document => "Dokumente",
            Category::Code => "Code & Build",
            Category::Data => "Daten & VMs",
            Category::System => "System & Temp",
            Category::Other => "Sonstige",
        }
    }

    pub fn color(self) -> Color32 {
        match self {
            Category::Video => Color32::from_rgb(224, 92, 92),
            Category::Image => Color32::from_rgb(230, 160, 60),
            Category::Audio => Color32::from_rgb(190, 110, 225),
            Category::Archive => Color32::from_rgb(170, 130, 80),
            Category::Program => Color32::from_rgb(80, 145, 230),
            Category::Document => Color32::from_rgb(80, 195, 165),
            Category::Code => Color32::from_rgb(150, 205, 90),
            Category::Data => Color32::from_rgb(110, 130, 175),
            Category::System => Color32::from_rgb(140, 140, 140),
            Category::Other => Color32::from_rgb(95, 110, 125),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Safety {
    Safe,
    Likely,
    Review,
}

impl Safety {
    pub fn label(self) -> &'static str {
        match self {
            Safety::Safe => "Sicher löschbar",
            Safety::Likely => "Wahrscheinlich löschbar",
            Safety::Review => "Prüfen",
        }
    }

    pub fn color(self) -> Color32 {
        match self {
            Safety::Safe => Color32::from_rgb(90, 200, 110),
            Safety::Likely => Color32::from_rgb(230, 200, 70),
            Safety::Review => Color32::from_rgb(240, 140, 60),
        }
    }
}

pub struct Candidate {
    pub node: u32,
    pub safety: Safety,
    pub reason: &'static str,
    /// False for things that must be removed another way (recycle bin, hibernation file).
    pub can_trash: bool,
}

pub struct ExtStat {
    pub ext: String,
    pub category: Category,
    pub size: u64,
    pub count: u64,
}

pub struct AgeBucket {
    pub label: &'static str,
    pub size: u64,
    pub count: u64,
}

pub struct Analysis {
    pub now: i64,
    pub top_files: Vec<u32>,
    pub extensions: Vec<ExtStat>,
    pub categories: Vec<(Category, u64, u64)>,
    pub age: Vec<AgeBucket>,
    pub cleanup: Vec<Candidate>,
}

const AGE_BUCKETS: [(i64, &str); 6] = [
    (30, "Jünger als 1 Monat"),
    (182, "1 – 6 Monate"),
    (365, "6 – 12 Monate"),
    (730, "1 – 2 Jahre"),
    (1825, "2 – 5 Jahre"),
    (i64::MAX, "Älter als 5 Jahre"),
];

const TOP_FILES: usize = 500;
const MAX_CANDIDATES: usize = 5000;

/// Size and count of files by extension and by age bucket.
#[derive(Default)]
struct Stats {
    exts: HashMap<String, (u64, u64)>,
    age: [(u64, u64); AGE_BUCKETS.len()],
}

impl Stats {
    fn add(&mut self, n: &Node, now: i64) {
        let ext = match n.name.rsplit_once('.') {
            Some((stem, e)) if !stem.is_empty() && e.len() <= 12 => e,
            _ => "",
        };
        let mut buf = [0u8; 12];
        buf[..ext.len()].copy_from_slice(ext.as_bytes());
        buf[..ext.len()].make_ascii_lowercase();
        let key = std::str::from_utf8(&buf[..ext.len()]).unwrap_or("");
        match self.exts.get_mut(key) {
            Some(e) => {
                e.0 += n.size;
                e.1 += 1;
            }
            None => {
                self.exts.insert(key.to_string(), (n.size, 1));
            }
        }

        let days = (now - n.modified) / 86_400;
        let bucket = AGE_BUCKETS.iter().position(|(max, _)| days < *max).unwrap_or(0);
        self.age[bucket].0 += n.size;
        self.age[bucket].1 += 1;
    }
}

impl Analysis {
    /// Takes the files of some nodes out of the statistics. Call before marking them as deleted.
    pub fn forget(&mut self, tree: &Tree, ids: &[u32]) {
        let mut gone = Stats::default();
        for n in ids.iter().flat_map(|&id| tree.subtree(id)).map(|i| tree.get(i)).filter(|n| !n.is_dir()) {
            gone.add(n, self.now);
        }
        for e in &mut self.extensions {
            let Some(&(size, count)) = gone.exts.get(&e.ext) else { continue };
            e.size = e.size.saturating_sub(size);
            e.count = e.count.saturating_sub(count);
            if let Some(c) = self.categories.iter_mut().find(|c| c.0 == e.category) {
                c.1 = c.1.saturating_sub(size);
                c.2 = c.2.saturating_sub(count);
            }
        }
        self.extensions.retain(|e| e.count > 0);
        self.extensions.sort_unstable_by(|a, b| b.size.cmp(&a.size));
        self.categories.retain(|c| c.2 > 0);
        self.categories.sort_unstable_by(|a, b| b.1.cmp(&a.1));
        for (bucket, (size, count)) in self.age.iter_mut().zip(gone.age) {
            bucket.size = bucket.size.saturating_sub(size);
            bucket.count = bucket.count.saturating_sub(count);
        }
    }
}

pub fn analyze(tree: &Tree) -> Analysis {
    let now = format::now();
    let mut files: Vec<(u64, u32)> = Vec::new();
    let mut stats = Stats::default();
    for (i, n) in tree.nodes.iter().enumerate() {
        if n.is_dir() || n.is_deleted() {
            continue;
        }
        files.push((n.size, i as u32));
        stats.add(n, now);
    }
    let Stats { exts, age } = stats;

    if files.len() > TOP_FILES {
        files.select_nth_unstable_by(TOP_FILES - 1, |a, b| b.0.cmp(&a.0));
        files.truncate(TOP_FILES);
    }
    files.sort_unstable_by(|a, b| b.0.cmp(&a.0));

    let mut categories: HashMap<Category, (u64, u64)> = HashMap::new();
    let mut extensions: Vec<ExtStat> = exts
        .into_iter()
        .map(|(ext, (size, count))| {
            let category = Category::of_ext(&ext);
            let c = categories.entry(category).or_default();
            c.0 += size;
            c.1 += count;
            ExtStat { ext, category, size, count }
        })
        .collect();
    extensions.sort_unstable_by(|a, b| b.size.cmp(&a.size));
    let mut categories: Vec<_> = categories.into_iter().map(|(c, (s, n))| (c, s, n)).collect();
    categories.sort_unstable_by(|a, b| b.1.cmp(&a.1));

    let mut cleanup = find_cleanup(tree, now);
    cleanup.sort_unstable_by(|a, b| tree.get(b.node).size.cmp(&tree.get(a.node).size));
    cleanup.truncate(MAX_CANDIDATES);

    Analysis {
        now,
        top_files: files.into_iter().map(|(_, i)| i).collect(),
        extensions,
        categories,
        age: AGE_BUCKETS
            .iter()
            .zip(age)
            .map(|((_, label), (size, count))| AgeBucket { label, size, count })
            .collect(),
        cleanup,
    }
}

type Rule = (Safety, &'static str, bool);

const CACHE_DIR_NAMES: [&str; 12] = [
    "cache",
    "cache2",
    "code cache",
    "gpucache",
    "shadercache",
    "dxcache",
    "d3dscache",
    "inetcache",
    "glcache",
    "grshadercache",
    "dawncache",
    "service worker",
];

const PACKAGE_CACHES: [&str; 8] = [
    "\\appdata\\local\\npm-cache",
    "\\appdata\\roaming\\npm-cache",
    "\\appdata\\local\\yarn\\cache",
    "\\appdata\\local\\pip\\cache",
    "\\appdata\\local\\pnpm\\store",
    "\\.nuget\\packages",
    "\\.gradle\\caches",
    "\\.cargo\\registry",
];

fn dir_rule(name: &str, path: &str, at_root: bool, beside_cargo_toml: bool) -> Option<Rule> {
    if path.ends_with("\\appdata\\local\\temp") || path.ends_with("\\windows\\temp") {
        return Some((Safety::Safe, "Temporäre Dateien", true));
    }
    if at_root && name == "$recycle.bin" {
        return Some((Safety::Safe, "Papierkorb – über den Papierkorb leeren", false));
    }
    if at_root && name == "windows.old" {
        return Some((
            Safety::Likely,
            "Alte Windows-Installation – mit Datenträgerbereinigung entfernen",
            false,
        ));
    }
    if path.ends_with("\\windows\\softwaredistribution\\download") {
        return Some((Safety::Safe, "Bereits installierte Windows-Updates (Downloads)", false));
    }
    if path.ends_with("\\windows\\minidump") || path.ends_with("\\appdata\\local\\crashdumps") {
        return Some((Safety::Safe, "Absturzberichte", true));
    }
    if path.ends_with("\\steamapps\\shadercache") {
        return Some((Safety::Safe, "Steam Shader-Cache (wird neu erzeugt)", true));
    }
    if path.contains("\\appdata\\") && CACHE_DIR_NAMES.contains(&name) {
        return Some((Safety::Safe, "App-/Browser-Cache (wird neu erzeugt)", true));
    }
    if PACKAGE_CACHES.iter().any(|p| path.ends_with(p)) {
        return Some((Safety::Likely, "Paket-Cache (wird bei Bedarf neu geladen)", true));
    }
    if name == "node_modules" {
        return Some((Safety::Likely, "Node-Abhängigkeiten – 'npm install' stellt sie wieder her", true));
    }
    if name == "target" && beside_cargo_toml {
        return Some((Safety::Likely, "Rust-Build-Ordner – 'cargo clean'", true));
    }
    if matches!(name, "__pycache__" | ".pytest_cache" | ".mypy_cache" | ".ruff_cache") {
        return Some((Safety::Safe, "Python-Cache", true));
    }
    None
}

const GIB: u64 = 1 << 30;

fn file_rule(name: &str, dir_path: &str, size: u64, age_days: i64, at_root: bool) -> Option<Rule> {
    let ext = name.rsplit_once('.').map_or("", |(_, e)| e);
    if ext == "dmp" {
        return Some((Safety::Safe, "Absturz-Speicherabbild", true));
    }
    if at_root && name == "hiberfil.sys" {
        return Some((
            Safety::Review,
            "Ruhezustand-Datei – rechts in den Details ausschalten oder halbieren",
            false,
        ));
    }
    if at_root && matches!(name, "pagefile.sys" | "swapfile.sys") {
        return None;
    }
    if dir_path.ends_with("\\downloads")
        && age_days > 90
        && matches!(ext, "exe" | "msi" | "zip" | "7z" | "rar" | "iso")
    {
        return Some((Safety::Review, "Alter Download (Installer/Archiv, über 90 Tage)", true));
    }
    if ext == "tmp" && size >= 10 << 20 {
        return Some((Safety::Likely, "Große temporäre Datei", true));
    }
    if ext == "log" && size >= 100 << 20 {
        return Some((Safety::Review, "Große Logdatei", true));
    }
    if size >= GIB && age_days > 365 && !dir_path.contains("\\windows") {
        return Some((Safety::Review, "Groß und seit über einem Jahr unverändert", true));
    }
    None
}

fn find_cleanup(tree: &Tree, now: i64) -> Vec<Candidate> {
    let mut out = Vec::new();
    let root_path = tree.get(Tree::ROOT).name.to_lowercase();
    let mut stack = vec![(Tree::ROOT, root_path.trim_end_matches('\\').to_string())];

    while let Some((dir, path)) = stack.pop() {
        let at_root = dir == Tree::ROOT;
        let beside_cargo_toml = tree
            .children(dir)
            .any(|c| !tree.get(c).is_dir() && tree.get(c).name.eq_ignore_ascii_case("cargo.toml"));

        for c in tree.children(dir) {
            let n = tree.get(c);
            if n.size == 0 {
                continue;
            }
            let name = n.name.to_lowercase();
            let rule = if n.is_dir() {
                let child_path = format!("{path}\\{name}");
                let rule = dir_rule(&name, &child_path, at_root, beside_cargo_toml);
                if rule.is_none() {
                    stack.push((c, child_path));
                }
                rule
            } else {
                file_rule(&name, &path, n.size, (now - n.modified) / 86_400, at_root)
            };
            if let Some((safety, reason, can_trash)) = rule {
                out.push(Candidate { node: c, safety, reason, can_trash });
            }
        }
    }
    out
}
