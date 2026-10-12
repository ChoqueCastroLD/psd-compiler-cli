//! Font discovery and lookup by PostScript name.
//!
//! Fonts come from files ([`FontDb::add_file`], [`FontDb::add_dir`]) or from bytes already in
//! memory ([`FontDb::add_font_data`]), which is how a browser build without a file system feeds
//! it. Every disk API degrades to "nothing added" where `std::fs` is unavailable.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use rustybuzz::ttf_parser;

const FONT_EXTENSIONS: [&str; 4] = ["ttf", "otf", "ttc", "otc"];
const FALLBACK_FAMILIES: [&str; 4] = ["dejavusans", "notosans", "liberationsans", "arial"];
const SERIF_FAMILIES: [&str; 5] = ["dejavuserif", "notoserif", "liberationserif", "timesnewroman", "times"];
const MONO_FAMILIES: [&str; 4] = ["dejavusansmono", "notosansmono", "liberationmono", "couriernew"];
const SERIF_HINTS: [&str; 12] = [
    "serif",
    "times",
    "georgia",
    "garamond",
    "minion",
    "baskerville",
    "bodoni",
    "caslon",
    "palatino",
    "cambria",
    "didot",
    "roman",
];
const MONO_HINTS: [&str; 6] = ["mono", "courier", "consol", "code", "menlo", "typewriter"];
/// Weight words, longest first so "semibold" is not read as "bold".
const WEIGHTS: [(&str, u16); 14] = [
    ("extralight", 200),
    ("ultralight", 200),
    ("extrabold", 800),
    ("ultrabold", 800),
    ("semibold", 600),
    ("demibold", 600),
    ("hairline", 100),
    ("medium", 500),
    ("light", 300),
    ("black", 900),
    ("heavy", 900),
    ("thin", 100),
    ("bold", 700),
    ("book", 400),
];

/// How a font name was resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Match {
    pub face: usize,
    /// The face belongs to the requested family.
    pub same_family: bool,
    /// The face is the one requested (or one of its family with the same style).
    pub exact: bool,
    /// Bold or italic were asked for but the face is not; draw them synthetically.
    pub synthetic_bold: bool,
    pub synthetic_italic: bool,
}

/// Weight and slant read from a font name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Style {
    weight: u16,
    italic: bool,
}

impl Style {
    fn parse(words: &str) -> Style {
        let w = normalize(words);
        let weight = WEIGHTS.iter().find(|(k, _)| w.contains(k)).map_or(400, |&(_, v)| v);
        let italic = w.contains("italic") || w.contains("oblique") || w.ends_with("it") || w.ends_with("itmt");
        Style { weight, italic }
    }

    /// The style part of a PostScript name, `Family-Style`.
    fn of_request(name: &str) -> Style {
        name.split_once('-').map_or(Style { weight: 400, italic: false }, |(_, s)| Style::parse(s))
    }

    fn of_face(postscript: &str, family: &str) -> Style {
        match postscript.split_once('-') {
            Some((_, s)) => Style::parse(s),
            None => Style::parse(&normalize(postscript).replacen(&normalize(family), "", 1)),
        }
    }

    /// Mismatch of `other` against this wanted style. As in CSS, ties go to lighter faces for
    /// weights up to 500 and to heavier ones above.
    fn distance(self, other: Style) -> u32 {
        let wrong_side = if self.weight > 500 { other.weight < self.weight } else { other.weight > self.weight };
        2 * self.weight.abs_diff(other.weight) as u32
            + wrong_side as u32
            + if self.italic == other.italic { 0 } else { 2000 }
    }
}

struct Face {
    /// The file the face comes from; `None` for fonts added from memory.
    path: Option<PathBuf>,
    index: u32,
    postscript_name: String,
    family: String,
    /// File faces are read on first use; memory faces start filled.
    data: OnceLock<Option<FontBytes>>,
}

/// The bytes of a font file: read from disk, or the caller's buffer (one for every face of a
/// collection).
enum FontBytes {
    Owned(Vec<u8>),
    Shared(Arc<dyn AsRef<[u8]> + Send + Sync>),
}

impl FontBytes {
    fn as_slice(&self) -> &[u8] {
        match self {
            FontBytes::Owned(v) => v,
            FontBytes::Shared(a) => (**a).as_ref(),
        }
    }
}

#[derive(Clone)]
struct Names {
    index: u32,
    postscript: String,
    family: String,
    full: String,
}

type CacheKey = (PathBuf, u64, u64);

/// A set of font faces, looked up by the PostScript names Photoshop stores in type layers.
///
/// Faces added first win when two share a name, so add explicit font folders before system fonts.
/// Font files are only read when a face is actually used.
#[derive(Default)]
pub struct FontDb {
    faces: Vec<Face>,
    by_name: HashMap<String, usize>,
    cache_path: Option<PathBuf>,
    cache: HashMap<CacheKey, Vec<Names>>,
    cache_dirty: bool,
}

fn normalize(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

impl FontDb {
    /// Creates an empty database.
    pub fn new() -> FontDb {
        FontDb::default()
    }

    /// Creates an empty database that remembers font names in `path`, so later runs skip parsing
    /// unchanged files. Call [`FontDb::save_cache`] after adding fonts.
    pub fn with_cache(path: impl Into<PathBuf>) -> FontDb {
        let path = path.into();
        let mut db = FontDb::default();
        if let Ok(text) = std::fs::read_to_string(&path) {
            for line in text.lines() {
                let f: Vec<&str> = line.split('\t').collect();
                let [file, mtime, size, index, postscript, family, full] = f[..] else { continue };
                let (Ok(mtime), Ok(size), Ok(index)) = (mtime.parse(), size.parse(), index.parse()) else { continue };
                db.cache.entry((PathBuf::from(file), mtime, size)).or_default().push(Names {
                    index,
                    postscript: postscript.into(),
                    family: family.into(),
                    full: full.into(),
                });
            }
        }
        db.cache_path = Some(path);
        db
    }

    /// Default cache location: `$XDG_CACHE_HOME/psd-compiler/fonts.tsv` or `~/.cache/psd-compiler/fonts.tsv`.
    pub fn default_cache_path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
        Some(base.join("psd-compiler").join("fonts.tsv"))
    }

    /// Writes the name cache if a cache path was set and new files were scanned.
    pub fn save_cache(&self) -> std::io::Result<()> {
        let Some(path) = self.cache_path.as_ref().filter(|_| self.cache_dirty) else { return Ok(()) };
        let mut out = String::new();
        for ((file, mtime, size), faces) in &self.cache {
            for n in faces {
                out += &format!(
                    "{}\t{mtime}\t{size}\t{}\t{}\t{}\t{}\n",
                    file.display(),
                    n.index,
                    n.postscript,
                    n.family,
                    n.full
                );
            }
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, out)
    }

    /// Folders where the operating system and the current user keep fonts.
    pub fn system_font_dirs() -> Vec<PathBuf> {
        let mut dirs = vec![];
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            dirs.extend([home.join(".fonts"), home.join(".local/share/fonts"), home.join("Library/Fonts")]);
        }
        if let Some(data) = std::env::var_os("XDG_DATA_HOME") {
            dirs.push(PathBuf::from(data).join("fonts"));
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            dirs.push(PathBuf::from(local).join("Microsoft\\Windows\\Fonts"));
        }
        if let Some(windir) = std::env::var_os("WINDIR") {
            dirs.push(PathBuf::from(windir).join("Fonts"));
        }
        dirs.extend(
            ["/usr/share/fonts", "/usr/local/share/fonts", "/Library/Fonts", "/System/Library/Fonts"]
                .map(PathBuf::from),
        );
        dirs.dedup();
        dirs
    }

    /// Adds every font under the system and user font folders. Returns the number of faces added.
    pub fn add_system_fonts(&mut self) -> usize {
        Self::system_font_dirs().iter().map(|d| self.add_dir(d)).sum()
    }

    /// Adds every `.ttf`, `.otf`, `.ttc` and `.otc` file under `dir`, recursively.
    /// Returns the number of faces added; missing folders add nothing.
    pub fn add_dir(&mut self, dir: impl AsRef<Path>) -> usize {
        let mut seen = std::collections::HashSet::new();
        self.add_dir_walk(dir.as_ref(), &mut seen)
    }

    /// Walks `dir` at any depth; `seen` holds canonical folders already visited, so symlink loops
    /// end.
    fn add_dir_walk(&mut self, dir: &Path, seen: &mut std::collections::HashSet<PathBuf>) -> usize {
        let Ok(real) = std::fs::canonicalize(dir) else { return 0 };
        if !seen.insert(real) {
            return 0;
        }
        let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        let mut added = 0;
        for p in paths {
            if p.is_dir() {
                added += self.add_dir_walk(&p, seen);
            } else if has_font_extension(&p) {
                added += self.add_file(&p);
            }
        }
        added
    }

    /// Adds the faces of one font file. Returns the number of faces added.
    pub fn add_file(&mut self, path: impl AsRef<Path>) -> usize {
        let path = path.as_ref();
        let Ok(meta) = std::fs::metadata(path) else { return 0 };
        let mtime =
            meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
        let key = (path.to_path_buf(), mtime, meta.len());
        let names = match self.cache.get(&key) {
            Some(n) => n.clone(),
            None => {
                let n = scan(path);
                self.cache.insert(key, n.clone());
                self.cache_dirty = true;
                n
            }
        };
        let count = names.len();
        for n in names {
            self.push(Some(path.to_path_buf()), n, OnceLock::new());
        }
        count
    }

    /// Adds the faces of a font file already in memory (`.ttf`, `.otf`, or every face of a `.ttc`
    /// / `.otc` collection), for example one the user picked in a browser. `data` is any byte
    /// buffer (`Vec<u8>`, `Arc<[u8]>`, `&'static [u8]`, another library's shared font blob); the
    /// faces share it and nothing is copied. Returns the number of faces added: 0 for bytes that
    /// are not a font. Like the other `add_*` methods, faces added first win name clashes.
    pub fn add_font_data<T: AsRef<[u8]> + Send + Sync + 'static>(&mut self, data: T) -> usize {
        let data: Arc<dyn AsRef<[u8]> + Send + Sync> = Arc::new(data);
        let names = scan_data((*data).as_ref());
        let count = names.len();
        for n in names {
            self.push(None, n, OnceLock::from(Some(FontBytes::Shared(Arc::clone(&data)))));
        }
        count
    }

    fn push(&mut self, path: Option<PathBuf>, n: Names, data: OnceLock<Option<FontBytes>>) {
        let id = self.faces.len();
        for name in [&n.postscript, &n.full] {
            if !name.is_empty() {
                self.by_name.entry(normalize(name)).or_insert(id);
            }
        }
        self.faces.push(Face { path, index: n.index, postscript_name: n.postscript, family: n.family, data });
    }

    /// Number of faces.
    pub fn len(&self) -> usize {
        self.faces.len()
    }

    /// Whether no faces were added.
    pub fn is_empty(&self) -> bool {
        self.faces.is_empty()
    }

    /// Whether a face matches `name` (PostScript or full name, case and punctuation insensitive).
    pub fn contains(&self, name: &str) -> bool {
        self.find(name).is_some()
    }

    /// File that provides `name`, if any. Fonts added with [`FontDb::add_font_data`] have no file.
    pub fn path_of(&self, name: &str) -> Option<&Path> {
        self.find(name).and_then(|i| self.faces[i].path.as_deref())
    }

    /// Makes `from` resolve to the face that provides `to`; returns false if `to` is unknown.
    pub fn alias(&mut self, from: &str, to: &str) -> bool {
        match self.find(to) {
            Some(i) => {
                self.by_name.insert(normalize(from), i);
                true
            }
            None => false,
        }
    }

    /// The face for `name`, exactly or from its family.
    pub(crate) fn find(&self, name: &str) -> Option<usize> {
        self.resolve(name).filter(|m| m.same_family).map(|m| m.face)
    }

    /// The face for `name`: the face itself, else the closest style of its family, else the
    /// closest style of a common family of the same kind (sans, serif or monospace).
    pub(crate) fn resolve(&self, name: &str) -> Option<Match> {
        let key = normalize(name);
        if let Some(&face) = self.by_name.get(&key) {
            return Some(Match {
                face,
                same_family: true,
                exact: true,
                synthetic_bold: false,
                synthetic_italic: false,
            });
        }
        let want = Style::of_request(name);
        let base = normalize(name.split('-').next().unwrap_or(""));
        if base.is_empty() {
            return None;
        }
        let family = |i: &usize| {
            let f = &self.faces[*i];
            normalize(&f.family) == base || normalize(f.postscript_name.split('-').next().unwrap_or("")) == base
        };
        if let Some(m) = self.closest(want, family) {
            return Some(Match {
                same_family: true,
                exact: want.distance(self.style(m)) == 0,
                ..self.matched(m, want)
            });
        }
        let fallbacks: &[&str] = match () {
            _ if MONO_HINTS.iter().any(|h| key.contains(h)) => &MONO_FAMILIES,
            _ if SERIF_HINTS.iter().any(|h| key.contains(h)) && !key.contains("sans") => &SERIF_FAMILIES,
            _ => &FALLBACK_FAMILIES,
        };
        fallbacks.iter().find_map(|fam| {
            let in_family = |i: &usize| normalize(&self.faces[*i].family) == *fam;
            self.closest(want, in_family).map(|m| self.matched(m, want))
        })
    }

    fn style(&self, i: usize) -> Style {
        Style::of_face(&self.faces[i].postscript_name, &self.faces[i].family)
    }

    /// The face passing `filter` whose style is nearest `want`; earlier faces win ties.
    fn closest(&self, want: Style, filter: impl Fn(&usize) -> bool) -> Option<usize> {
        (0..self.faces.len()).filter(filter).min_by_key(|&i| want.distance(self.style(i)))
    }

    fn matched(&self, face: usize, want: Style) -> Match {
        let got = self.style(face);
        Match {
            face,
            same_family: false,
            exact: false,
            synthetic_bold: want.weight >= 600 && got.weight < 600,
            synthetic_italic: want.italic && !got.italic,
        }
    }

    /// PostScript name of face `i`.
    pub(crate) fn name(&self, i: usize) -> &str {
        &self.faces[i].postscript_name
    }

    pub(crate) fn face(&self, i: usize) -> Option<rustybuzz::Face<'_>> {
        let f = &self.faces[i];
        let data = f
            .data
            .get_or_init(|| f.path.as_ref().and_then(|p| std::fs::read(p).ok()).map(FontBytes::Owned))
            .as_ref()?;
        rustybuzz::Face::from_slice(data.as_slice(), f.index)
    }

    pub(crate) fn has_glyph(&self, i: usize, c: char) -> bool {
        self.face(i).is_some_and(|f| f.glyph_index(c).is_some())
    }

    /// A face that covers `c`, preferring common sans-serif families.
    pub(crate) fn fallback_for(&self, c: char) -> Option<usize> {
        for family in FALLBACK_FAMILIES {
            let found = self
                .faces
                .iter()
                .position(|f| normalize(&f.postscript_name) == family || normalize(&f.family) == family);
            if let Some(i) = found.filter(|&i| self.has_glyph(i, c)) {
                return Some(i);
            }
        }
        (0..self.faces.len()).find(|&i| self.has_glyph(i, c))
    }
}

fn has_font_extension(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| FONT_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
}

fn scan(path: &Path) -> Vec<Names> {
    let Ok(data) = std::fs::read(path) else { return vec![] };
    scan_data(&data)
}

/// The names of every face in a font file or collection; empty for anything else.
fn scan_data(data: &[u8]) -> Vec<Names> {
    let count = ttf_parser::fonts_in_collection(data).unwrap_or(1);
    (0..count)
        .filter_map(|index| {
            let face = ttf_parser::Face::parse(data, index).ok()?;
            let mut n = Names { index, postscript: String::new(), family: String::new(), full: String::new() };
            for name in face.names() {
                let Some(s) = name.to_string() else { continue };
                let s = s.replace(['\t', '\n', '\r'], " ");
                let slot = match name.name_id {
                    ttf_parser::name_id::POST_SCRIPT_NAME => &mut n.postscript,
                    ttf_parser::name_id::FAMILY => &mut n.family,
                    ttf_parser::name_id::FULL_NAME => &mut n.full,
                    _ => continue,
                };
                if slot.is_empty() {
                    *slot = s;
                }
            }
            Some(n)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Registers a face as coming from `path` without reading anything.
    fn add(db: &mut FontDb, path: &str, n: Names) {
        db.push(Some(PathBuf::from(path)), n, OnceLock::new());
    }

    fn names(ps: &str, family: &str) -> Names {
        Names { index: 0, postscript: ps.into(), family: family.into(), full: format!("{family} Full") }
    }

    #[test]
    fn normalizes_names() {
        assert_eq!(normalize("Comic Sans-MS_Bold"), "comicsansmsbold");
    }

    #[test]
    fn finds_by_postscript_full_and_family_prefix() {
        let mut db = FontDb::new();
        add(&mut db, "/a.ttf", names("Anton-Regular", "Anton"));
        add(&mut db, "/b.ttf", names("WildWords", "Wild Words"));
        assert_eq!(db.find("anton-regular"), Some(0));
        assert_eq!(db.find("Wild Words Full"), Some(1));
        assert_eq!(db.find("Anton-Italic"), Some(0));
        assert!(db.resolve("Anton-Italic").unwrap().synthetic_italic);
        assert_eq!(db.find("Missing-Bold"), None);
        assert_eq!(db.find(""), None);
        assert_eq!(db.len(), 2);
    }

    #[test]
    fn picks_the_closest_style_of_the_family() {
        let mut db = FontDb::new();
        for ps in ["Lato-Regular", "Lato-Bold", "Lato-Italic", "Lato-BlackItalic", "Lato-SemiBold"] {
            add(&mut db, "/lato.ttf", names(ps, "Lato"));
        }
        let pick = |n: &str| db.name(db.resolve(n).unwrap().face).to_owned();
        assert_eq!(pick("Lato-Bold"), "Lato-Bold");
        assert_eq!(pick("Lato-ExtraBold"), "Lato-Bold");
        assert_eq!(pick("Lato-BoldItalic"), "Lato-BlackItalic");
        assert_eq!(pick("Lato-LightItalic"), "Lato-Italic");
        assert_eq!(pick("Lato-Medium"), "Lato-Regular");
        let m = db.resolve("Lato-ExtraBold").unwrap();
        assert!(m.same_family && !m.exact && !m.synthetic_bold);
    }

    #[test]
    fn falls_back_to_a_family_of_the_same_kind() {
        let mut db = FontDb::new();
        add(&mut db, "/s.ttf", names("DejaVuSans", "DejaVu Sans"));
        add(&mut db, "/sb.ttf", names("DejaVuSans-Bold", "DejaVu Sans"));
        add(&mut db, "/r.ttf", names("DejaVuSerif", "DejaVu Serif"));
        add(&mut db, "/m.ttf", names("DejaVuSansMono", "DejaVu Sans Mono"));
        let pick = |n: &str| db.name(db.resolve(n).unwrap().face).to_owned();
        assert_eq!(pick("Helvetica-Bold"), "DejaVuSans-Bold");
        assert_eq!(pick("TimesNewRomanPS-BoldMT"), "DejaVuSerif");
        assert!(db.resolve("TimesNewRomanPS-BoldMT").unwrap().synthetic_bold);
        assert_eq!(pick("CourierNewPSMT"), "DejaVuSansMono");
        assert_eq!(db.find("Helvetica-Bold"), None);
    }

    #[test]
    fn aliases_redirect_names() {
        let mut db = FontDb::new();
        add(&mut db, "/a.ttf", names("Anton-Regular", "Anton"));
        assert!(db.alias("CCWildWords-Regular", "Anton-Regular"));
        assert!(!db.alias("X", "Nope"));
        assert_eq!(db.resolve("CCWildWords-Regular").map(|m| (m.face, m.exact)), Some((0, true)));
    }

    #[test]
    fn first_added_face_wins() {
        let mut db = FontDb::new();
        add(&mut db, "/project/Anton.ttf", names("Anton-Regular", "Anton"));
        add(&mut db, "/usr/Anton.ttf", names("Anton-Regular", "Anton"));
        assert_eq!(db.path_of("Anton-Regular"), Some(Path::new("/project/Anton.ttf")));
    }

    fn system_font(paths: &[&str]) -> Option<Vec<u8>> {
        paths.iter().find_map(|p| std::fs::read(p).ok())
    }

    #[test]
    fn font_data_that_is_not_a_font_adds_nothing() {
        let mut db = FontDb::new();
        assert_eq!(db.add_font_data(Vec::new()), 0);
        assert_eq!(db.add_font_data(&b""[..]), 0);
        assert_eq!(db.add_font_data(b"not a font at all".to_vec()), 0);
        assert_eq!(db.add_font_data(b"ttcf\0\x01\0\0\xff\xff\xff\xff".to_vec()), 0);
        assert!(db.is_empty());
        let Some(font) = system_font(&["/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"]) else { return };
        for cut in [1, 12, 100, 1000, font.len() / 2] {
            let mut db = FontDb::new();
            db.add_font_data(font[..cut].to_vec());
            for i in 0..db.len() {
                // A face whose tables are cut short is simply unusable.
                let _ = db.has_glyph(i, 'A');
            }
        }
    }

    #[test]
    fn adds_fonts_from_memory() {
        let Some(font) = system_font(&[
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
            "/Library/Fonts/Arial.ttf",
        ]) else {
            return;
        };
        let data: Arc<[u8]> = font.into();
        let mut db = FontDb::new();
        assert_eq!(db.add_font_data(Arc::clone(&data)), 1);
        assert_eq!(Arc::strong_count(&data), 2, "the face shares the caller's bytes");
        let name = db.name(0).to_owned();
        assert!(db.contains(&name));
        assert_eq!(db.path_of(&name), None);
        assert!(db.face(0).is_some());
        assert!(db.has_glyph(0, 'A'));
        assert_eq!(db.fallback_for('A'), Some(0));
        // Faces added first win, whatever their source.
        add(&mut db, "/later.ttf", names(&name, "Later"));
        assert_eq!(db.find(&name), Some(0));
    }

    #[test]
    fn adds_every_face_of_a_collection_from_memory() {
        let Some(font) = system_font(&["/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc"]) else { return };
        let faces = ttf_parser::fonts_in_collection(&font).unwrap_or(1) as usize;
        let data: Arc<[u8]> = font.into();
        let mut db = FontDb::new();
        assert_eq!(db.add_font_data(Arc::clone(&data)), faces);
        assert!(faces > 1);
        assert_eq!(Arc::strong_count(&data), 2, "one buffer for every face");
        assert!((0..faces).all(|i| db.has_glyph(i, '字')));
    }

    #[test]
    fn missing_dirs_and_files_add_nothing() {
        let mut db = FontDb::new();
        assert_eq!(db.add_dir("/definitely/not/here"), 0);
        assert_eq!(db.add_file("/definitely/not/here.ttf"), 0);
        assert!(db.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn walks_deep_folders_and_survives_symlink_loops() {
        let Some(font) = ["/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf", "/Library/Fonts/Arial.ttf"]
            .iter()
            .map(Path::new)
            .find(|p| p.exists())
        else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("a/b/c/d/e/f/g/h/i");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::copy(font, deep.join("font.ttf")).unwrap();
        std::os::unix::fs::symlink(dir.path(), deep.join("loop")).unwrap();
        let mut db = FontDb::new();
        assert_eq!(db.add_dir(dir.path()), 1);
    }

    #[test]
    fn cache_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("fonts.tsv");
        let font = dir.path().join("fake.ttf");
        std::fs::write(&font, b"not a font").unwrap();
        let mut db = FontDb::with_cache(&cache);
        assert_eq!(db.add_dir(dir.path()), 0);
        db.save_cache().unwrap();
        assert!(cache.exists());
        let db = FontDb::with_cache(&cache);
        assert_eq!(db.cache.len(), 0);
        assert!(has_font_extension(Path::new("x.OTF")));
        assert!(!has_font_extension(Path::new("x.woff")));
    }
}
