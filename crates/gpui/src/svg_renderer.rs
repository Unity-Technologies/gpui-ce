use crate::{
    AssetRegistry, DevicePixels, IsZero, RenderImage, Result, SharedString, Size,
    swap_rgba_pa_to_bgra,
};
use image::Frame;
use resvg::tiny_skia::Pixmap;
use skrifa::{FontRef, MetadataProvider};
use smallvec::SmallVec;
use std::{
    collections::HashMap,
    hash::Hash,
    sync::{Arc, LazyLock, OnceLock},
};

#[cfg(target_os = "macos")]
const EMOJI_FONT_FAMILIES: &[&str] = &["Apple Color Emoji", ".AppleColorEmojiUI"];

#[cfg(target_os = "windows")]
const EMOJI_FONT_FAMILIES: &[&str] = &["Segoe UI Emoji", "Segoe UI Symbol"];

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
const EMOJI_FONT_FAMILIES: &[&str] = &[
    "Noto Color Emoji",
    "Emoji One",
    "Twitter Color Emoji",
    "JoyPixels",
];

#[cfg(not(any(
    target_os = "macos",
    target_os = "windows",
    target_os = "linux",
    target_os = "freebsd",
)))]
const EMOJI_FONT_FAMILIES: &[&str] = &[];

fn is_emoji_presentation(c: char) -> bool {
    static EMOJI_PRESENTATION_REGEX: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new("\\p{Emoji_Presentation}").unwrap());
    let mut buf = [0u8; 4];
    EMOJI_PRESENTATION_REGEX.is_match(c.encode_utf8(&mut buf))
}

fn font_has_char(db: &usvg::fontdb::Database, id: usvg::fontdb::ID, ch: char) -> bool {
    db.with_face_data(id, |font_data, face_index| {
        FontRef::from_index(font_data, face_index)
            .ok()
            .and_then(|face| face.charmap().map(ch))
            .is_some()
    })
    .unwrap_or(false)
}

fn select_emoji_font(
    ch: char,
    fonts: &[usvg::fontdb::ID],
    db: &usvg::fontdb::Database,
    families: &[&str],
) -> Option<usvg::fontdb::ID> {
    for family_name in families {
        let query = usvg::fontdb::Query {
            families: &[usvg::fontdb::Family::Name(family_name)],
            weight: usvg::fontdb::Weight(400),
            stretch: usvg::fontdb::Stretch::Normal,
            style: usvg::fontdb::Style::Normal,
        };

        let Some(id) = db.query(&query) else {
            continue;
        };

        if fonts.contains(&id) || !font_has_char(db, id, ch) {
            continue;
        }

        return Some(id);
    }

    None
}

static SYSTEM_FONT_DB: LazyLock<Arc<usvg::fontdb::Database>> = LazyLock::new(|| {
    let mut db = usvg::fontdb::Database::new();
    db.load_system_fonts();
    Arc::new(db)
});

/// Resolves SVG text fonts from the system fonts plus the bundled fonts.
///
/// The font database is built on first use, so code paths that never render
/// SVG text (e.g. tests) do not pay for cloning the system database.
struct SvgFontResolver {
    asset_registry: Arc<AssetRegistry>,
    state: OnceLock<FontState>,
}

struct FontState {
    db: Arc<usvg::fontdb::Database>,
    ids: Vec<usvg::fontdb::ID>,
    keys: HashMap<usvg::fontdb::ID, usvg::FontKey>,
    // Keys are the face's position in `db.faces()`, the scheme `FontdbResolver` uses.
    inner: usvg::FontdbResolver,
}

impl FontState {
    fn new(asset_registry: &AssetRegistry) -> Self {
        let mut db = (**SYSTEM_FONT_DB).clone();
        load_bundled_fonts(asset_registry, &mut db);
        fix_generic_font_families(&mut db);
        let db = Arc::new(db);
        let ids: Vec<_> = db.faces().map(|face| face.id).collect();
        let keys = ids
            .iter()
            .enumerate()
            .map(|(i, id)| (*id, usvg::FontKey(i as u64)))
            .collect();
        let inner = usvg::FontdbResolver::new({
            let db = db.clone();
            move || db
        });
        Self {
            db,
            ids,
            keys,
            inner,
        }
    }

    fn id(&self, key: usvg::FontKey) -> Option<usvg::fontdb::ID> {
        self.ids.get(usize::try_from(key.0).ok()?).copied()
    }
}

impl SvgFontResolver {
    fn new(asset_registry: Arc<AssetRegistry>) -> Self {
        Self {
            asset_registry,
            state: OnceLock::new(),
        }
    }

    fn state(&self) -> &FontState {
        self.state
            .get_or_init(|| FontState::new(&self.asset_registry))
    }
}

impl usvg::FontResolver for SvgFontResolver {
    fn select_font(&self, font: &usvg::Font) -> Option<usvg::FontKey> {
        let state = self.state();
        if let Some(key) = state.inner.select_font(font) {
            return Some(key);
        }
        // fontdb doesn't recognize CSS system font keywords like "system-ui"
        // or "ui-sans-serif", so fall back to sans-serif before any face.
        let sans_query = usvg::fontdb::Query {
            families: &[usvg::fontdb::Family::SansSerif],
            ..Default::default()
        };
        let id = state
            .db
            .query(&sans_query)
            .or_else(|| state.db.faces().next().map(|f| f.id))?;
        state.keys.get(&id).copied()
    }

    fn select_fallback(
        &self,
        c: char,
        font: &usvg::Font,
        used: &[usvg::FontKey],
    ) -> Option<usvg::FontKey> {
        let state = self.state();
        if is_emoji_presentation(c) {
            let used_ids: Vec<_> = used.iter().filter_map(|key| state.id(*key)).collect();
            if let Some(id) = select_emoji_font(c, &used_ids, &state.db, EMOJI_FONT_FAMILIES) {
                return state.keys.get(&id).copied();
            }
        }
        state.inner.select_fallback(c, font, used)
    }

    fn load(&self, key: usvg::FontKey) -> Option<usvg::FontData> {
        self.state().inner.load(key)
    }
}

/// The multiplier used when [`SvgRenderer::render_parsed`] rasterizes a scale-factor request.
///
/// The SVG is drawn at this multiple of the requested size and tagged with the same factor. It is
/// then displayed at the requested logical size, with smoother edges.
pub const SMOOTH_SVG_SCALE_FACTOR: f32 = 2.;

#[derive(Clone, PartialEq, Hash, Eq)]
#[expect(missing_docs)]
pub struct RenderSvgParams {
    pub path: SharedString,
    pub size: Size<DevicePixels>,
}

/// Parses and rasterizes SVG documents, resolving their fonts from the app's [`crate::AssetRegistry`].
///
/// The app holds one, and [`crate::App::svg_renderer`] returns it. The renderer looks for
/// `fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf` and `fonts/lilex/Lilex-Regular.ttf` in the registry
/// and loads each as a font. It logs a warning when one is missing, and falls back to system emoji
/// fonts for emoji.
#[derive(Clone)]
pub struct SvgRenderer {
    asset_registry: Arc<AssetRegistry>,
    usvg_options: Arc<usvg::Options>,
    font_resolver: Arc<SvgFontResolver>,
}

/// A parsed SVG document that can be rasterized at any scale.
///
/// Produced by [`SvgRenderer::parse_svg`] and rasterized by
/// [`SvgRenderer::render_parsed`]. Parsing resolves fonts and converts text to paths. Retain this
/// value when the same SVG will be rasterized at several scales so that the parse cost is paid
/// only once.
pub struct ParsedSvg(usvg::Tree);

/// The size at which [`SvgRenderer::render_parsed`] rasterizes an SVG.
#[derive(Clone, Copy)]
pub enum SvgSize {
    /// A width in device pixels. The height follows the SVG's aspect ratio.
    Size(Size<DevicePixels>),
    /// An exact width and height in device pixels. The SVG is stretched if the ratio differs.
    ExactSize(Size<DevicePixels>),
    /// A multiple of the SVG's own size, in logical pixels. `1.0` is the natural size.
    ScaleFactor(f32),
}

impl From<f32> for SvgSize {
    fn from(scale_factor: f32) -> Self {
        Self::ScaleFactor(scale_factor)
    }
}

impl SvgRenderer {
    /// Creates a renderer that loads fonts and files from `asset_registry`.
    ///
    /// [`crate::Application::with_assets`] creates one for you. System fonts are scanned once per process,
    /// the first time a font is needed.
    pub fn new(asset_registry: Arc<AssetRegistry>) -> Self {
        Self {
            font_resolver: Arc::new(SvgFontResolver::new(asset_registry.clone())),
            asset_registry,
            usvg_options: Arc::new(usvg::Options::default()),
        }
    }

    fn parse_tree(&self, bytes: &[u8]) -> Result<usvg::Tree, usvg::Error> {
        let resolvers = usvg::Resolvers {
            font: &*self.font_resolver,
            ..Default::default()
        };
        usvg::Tree::from_data(bytes, &self.usvg_options, &resolvers)
    }

    /// Parses SVG bytes into a [`ParsedSvg`], which can then be rasterized at any size.
    ///
    /// # Errors
    ///
    /// Returns a `usvg::Error` if `bytes` is not a valid SVG document.
    #[tracing::instrument(skip_all)]
    pub fn parse_svg(&self, bytes: &[u8]) -> Result<ParsedSvg, usvg::Error> {
        self.parse_tree(bytes).map(ParsedSvg)
    }

    /// Rasterizes a parsed SVG at `size` into a [`RenderImage`].
    ///
    /// A scale-factor size is drawn at [`SMOOTH_SVG_SCALE_FACTOR`] times the requested size, and the
    /// image is marked so that it displays at the logical size. `Size` and `ExactSize` use device
    /// pixels and are not scaled further. A result larger than 8192 pixels on either side is scaled
    /// down to fit.
    ///
    /// # Errors
    ///
    /// Returns a `usvg::Error` if the rasterized size is zero, such as for a zero requested size.
    #[tracing::instrument(skip_all)]
    pub fn render_parsed(
        &self,
        svg: &ParsedSvg,
        size: impl Into<SvgSize>,
    ) -> Result<Arc<RenderImage>, usvg::Error> {
        let (size, image_scale_factor) = match size.into() {
            SvgSize::Size(size) => (SvgSize::Size(size), 1.0),
            SvgSize::ExactSize(size) => (SvgSize::ExactSize(size), 1.0),
            SvgSize::ScaleFactor(scale_factor) => (
                SvgSize::ScaleFactor(scale_factor * SMOOTH_SVG_SCALE_FACTOR),
                SMOOTH_SVG_SCALE_FACTOR,
            ),
        };
        let pixmap = rasterize_tree(&svg.0, size)?;
        let mut buffer =
            image::ImageBuffer::from_raw(pixmap.width(), pixmap.height(), pixmap.take()).unwrap();

        for pixel in buffer.chunks_exact_mut(4) {
            swap_rgba_pa_to_bgra(pixel);
        }

        let mut image = RenderImage::new(SmallVec::from_const([Frame::new(buffer)]));
        image.scale_factor = image_scale_factor;
        Ok(Arc::new(image))
    }

    /// Parses and rasterizes `bytes` at a logical `scale_factor`, in one call.
    ///
    /// This is [`SvgRenderer::parse_svg`] followed by [`SvgRenderer::render_parsed`] with
    /// [`SvgSize::ScaleFactor`]. If you need the same SVG at several sizes, parse it once and call
    /// `render_parsed` for each size.
    ///
    /// # Errors
    ///
    /// Returns a `usvg::Error` if `bytes` is not a valid SVG, or if the rasterized size is zero.
    ///
    /// # Examples
    ///
    /// ```
    /// # use gpui::*;
    /// # use std::sync::Arc;
    /// let renderer = SvgRenderer::new(Arc::new(AssetRegistry::default()));
    /// let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="12"></svg>"#;
    /// let image = renderer.render_single_frame(svg, 1.0).unwrap();
    ///
    /// assert_eq!(image.frame_count(), 1);
    /// ```
    pub fn render_single_frame(
        &self,
        bytes: &[u8],
        scale_factor: f32,
    ) -> Result<Arc<RenderImage>, usvg::Error> {
        let svg = self.parse_svg(bytes)?;
        self.render_parsed(&svg, scale_factor)
    }

    pub(crate) fn render_alpha_mask(
        &self,
        params: &RenderSvgParams,
        bytes: Option<&[u8]>,
    ) -> Result<Option<(Size<DevicePixels>, Vec<u8>)>> {
        anyhow::ensure!(!params.size.is_zero(), "can't render at a zero size");

        let render_pixmap = |bytes| {
            let pixmap = self.render_pixmap(bytes, SvgSize::Size(params.size))?;

            // Convert the pixmap's pixels into an alpha mask.
            let size = Size::new(
                DevicePixels(pixmap.width() as i32),
                DevicePixels(pixmap.height() as i32),
            );
            let alpha_mask = pixmap
                .pixels()
                .iter()
                .map(|p| p.alpha())
                .collect::<Vec<_>>();

            Ok(Some((size, alpha_mask)))
        };

        if let Some(bytes) = bytes {
            render_pixmap(bytes)
        } else if let Some(bytes) = self.asset_registry.load(&params.path) {
            render_pixmap(&bytes)
        } else {
            Ok(None)
        }
    }

    fn render_pixmap(&self, bytes: &[u8], size: SvgSize) -> Result<Pixmap, usvg::Error> {
        let tree = self.parse_tree(bytes)?;
        rasterize_tree(&tree, size)
    }
}

fn rasterize_tree(tree: &usvg::Tree, size: SvgSize) -> Result<Pixmap, usvg::Error> {
    // Cap the size of the rendered pixmap to avoid texture allocation panics
    // Related issue: #56466
    const MAX_SIZE: f32 = 8192.0;

    let svg_size = tree.size();
    let (mut width, mut height) = match size {
        SvgSize::Size(size) => {
            let scale = i32::from(size.width) as f32 / svg_size.width();
            (svg_size.width() * scale, svg_size.height() * scale)
        }
        SvgSize::ExactSize(size) => (i32::from(size.width) as f32, i32::from(size.height) as f32),
        SvgSize::ScaleFactor(scale) => (svg_size.width() * scale, svg_size.height() * scale),
    };

    if width > MAX_SIZE {
        log::warn!("Attempted to render pixmap where width ({width}) > MAX_SIZE ({MAX_SIZE})");
    }
    if height > MAX_SIZE {
        log::warn!("Attempted to render pixmap where height ({height}) > MAX_SIZE ({MAX_SIZE})");
    }
    let scale = (MAX_SIZE / width).min(MAX_SIZE / height).min(1.0);
    width *= scale;
    height *= scale;

    // Render the SVG to a pixmap with the specified width and height.
    let mut pixmap = resvg::tiny_skia::Pixmap::new(width as u32, height as u32)
        .ok_or(usvg::Error::InvalidSize)?;

    let transform = resvg::tiny_skia::Transform::from_scale(
        width / svg_size.width(),
        height / svg_size.height(),
    );

    resvg::render(tree, transform, &mut pixmap.as_mut());

    Ok(pixmap)
}

fn load_bundled_fonts(asset_database: &AssetRegistry, db: &mut usvg::fontdb::Database) {
    let font_paths = [
        "fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf",
        "fonts/lilex/Lilex-Regular.ttf",
    ];
    for path in font_paths {
        match asset_database.load(path) {
            Some(data) => db.load_font_data(data.into_owned()),
            None => log::warn!("Bundled font not found: {path}"),
        }
    }
}

// fontdb defaults generic families to Microsoft fonts ("Arial", "Times New Roman")
// which aren't installed on most Linux systems. fontconfig normally overrides these,
// but when it fails the defaults remain and all generic family queries return None.
fn fix_generic_font_families(db: &mut usvg::fontdb::Database) {
    use usvg::fontdb::{Family, Query};

    let families_and_fallbacks: &[(Family<'_>, &str)] = &[
        (Family::SansSerif, "IBM Plex Sans"),
        // No serif font bundled; use sans-serif as best available fallback.
        (Family::Serif, "IBM Plex Sans"),
        (Family::Monospace, "Lilex"),
        (Family::Cursive, "IBM Plex Sans"),
        (Family::Fantasy, "IBM Plex Sans"),
    ];

    for (family, fallback_name) in families_and_fallbacks {
        let query = Query {
            families: &[*family],
            ..Default::default()
        };
        if db.query(&query).is_none() {
            match family {
                Family::SansSerif => db.set_sans_serif_family(*fallback_name),
                Family::Serif => db.set_serif_family(*fallback_name),
                Family::Monospace => db.set_monospace_family(*fallback_name),
                Family::Cursive => db.set_cursive_family(*fallback_name),
                Family::Fantasy => db.set_fantasy_family(*fallback_name),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use usvg::fontdb::{Database, Family, Query};

    #[test]
    fn renders_parsed_svg_at_requested_size() -> Result<()> {
        let renderer = SvgRenderer::new(Arc::new(AssetRegistry::default()));
        let svg = renderer.parse_svg(
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="24pt" height="12pt"></svg>"#,
        )?;
        let requested_size = Size::new(DevicePixels(24), DevicePixels(12));
        let image = renderer.render_parsed(&svg, SvgSize::ExactSize(requested_size))?;

        assert_eq!(image.size(0), requested_size);
        Ok(())
    }

    #[test]
    fn preserves_aspect_ratio_for_width_constrained_size() -> Result<()> {
        let renderer = SvgRenderer::new(Arc::new(AssetRegistry::default()));
        let svg = renderer.parse_svg(
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="24pt" height="12pt"></svg>"#,
        )?;
        let image = renderer.render_parsed(
            &svg,
            SvgSize::Size(Size::new(DevicePixels(24), DevicePixels(24))),
        )?;

        assert_eq!(image.size(0), Size::new(DevicePixels(24), DevicePixels(12)));
        Ok(())
    }

    fn db_with_bundled_fonts() -> Database {
        let mut db = Database::new();
        db.load_font_data(gpui_fonts::IBM_PLEX.to_vec());
        db.load_font_data(gpui_fonts::LILEX.to_vec());
        db
    }

    #[test]
    fn text_with_split_glyph_clusters_in_mixed_fonts_does_not_panic() {
        let mut db = Database::new();
        db.load_font_data(gpui_fonts::IBM_PLEX.to_vec());
        db.load_font_data(gpui_fonts::LILEX.to_vec());
        let font_resolver = usvg::FontdbResolver::new(move || db);
        let resolvers = usvg::Resolvers {
            font: &font_resolver,
            ..Default::default()
        };

        // A base letter followed by a stack of combining marks. Under HarfBuzz's
        // default cluster merging every mark glyph shares the base's byte index,
        // which is the "glyph splitting" condition that triggered the panic. The
        // chunk must use two different fonts so the buggy merge path runs.
        let zalgo = "e\u{0301}\u{0302}\u{0303}\u{0304}\u{0306}\u{0307}\u{0308}\u{030a}";
        let svg = format!(
            r#"<svg viewBox="0 0 200 200" xmlns="http://www.w3.org/2000/svg"><text font-family="Lilex" font-size="32">{zalgo}<tspan font-family="IBM Plex Sans">{zalgo}</tspan></text></svg>"#
        );

        // Before the fix this aborts via panic with a message like
        // "removal index (is 5) should be < len (is 5)".
        usvg::Tree::from_data(svg.as_bytes(), &usvg::Options::default(), &resolvers)
            .expect("SVG with mixed-font text should parse");
    }

    #[test]
    fn test_is_emoji_presentation() {
        let cases = [
            ("a", false),
            ("Z", false),
            ("1", false),
            ("#", false),
            ("*", false),
            ("漢", false),
            ("中", false),
            ("カ", false),
            ("©", false),
            ("♥", false),
            ("😀", true),
            ("✅", true),
            ("🇺🇸", true),
            // SVG fallback is not cluster-aware yet
            ("©️", false),
            ("♥️", false),
            ("1️⃣", false),
        ];
        for (s, expected) in cases {
            assert_eq!(
                is_emoji_presentation(s.chars().next().unwrap()),
                expected,
                "for char {:?}",
                s
            );
        }
    }

    #[test]
    fn fix_generic_font_families_sets_all_families() {
        let mut db = db_with_bundled_fonts();
        fix_generic_font_families(&mut db);

        let families = [
            Family::SansSerif,
            Family::Serif,
            Family::Monospace,
            Family::Cursive,
            Family::Fantasy,
        ];

        for family in families {
            let query = Query {
                families: &[family],
                ..Default::default()
            };
            assert!(
                db.query(&query).is_some(),
                "Expected generic family {family:?} to resolve after fix_generic_font_families"
            );
        }
    }

    #[test]
    fn displacement_map_with_layer_wider_than_filter_region_does_not_panic() -> Result<()> {
        let renderer = SvgRenderer::new(Arc::new(AssetRegistry::default()));
        let image = renderer.render_single_frame(
            br##"<svg xmlns="http://www.w3.org/2000/svg" width="800" height="533.333"><filter id="f" x="-5" y="-5" width="100%" height="100%" filterUnits="userSpaceOnUse" color-interpolation-filters="sRGB"><feFlood flood-color="#808080" result="map"/><feDisplacementMap in="SourceGraphic" in2="map" scale="5" xChannelSelector="R" yChannelSelector="G"/></filter><rect width="8" height="8" transform="translate(557.05 436.333)" filter="url(#f)"/></svg>"##,
            1.,
        )?;

        let size = image.size(0);
        assert_eq!(size, Size::new(DevicePixels(1600), DevicePixels(1066)));
        let rect_center_alpha = (880 * size.width.0 as usize + 1122) * 4 + 3;
        assert_eq!(
            image.as_bytes(0).map(|bytes| bytes[rect_center_alpha]),
            Some(255)
        );
        Ok(())
    }

    #[test]
    fn renders_gzip_compressed_svg() -> Result<()> {
        let svgz = [
            0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xb3, 0x29, 0x2e, 0x4b,
            0x57, 0xa8, 0xc8, 0xcd, 0xc9, 0x2b, 0xb6, 0x55, 0xca, 0x28, 0x29, 0x29, 0xb0, 0xd2,
            0xd7, 0x2f, 0x2f, 0x2f, 0xd7, 0x2b, 0x37, 0xd6, 0xcb, 0x2f, 0x4a, 0xd7, 0x37, 0x32,
            0x30, 0x30, 0xd0, 0x07, 0xaa, 0x50, 0x52, 0x28, 0xcf, 0x4c, 0x29, 0xc9, 0xb0, 0x55,
            0x32, 0x56, 0x52, 0xc8, 0x48, 0xcd, 0x4c, 0xcf, 0x28, 0xb1, 0x55, 0x32, 0x52, 0xd2,
            0xb7, 0x03, 0x00, 0x25, 0x08, 0xdc, 0x66, 0x3e, 0x00, 0x00, 0x00,
        ];
        let image =
            SvgRenderer::new(Arc::new(AssetRegistry::default())).render_single_frame(&svgz, 1.)?;

        assert_eq!(image.size(0), Size::new(DevicePixels(6), DevicePixels(4)));
        Ok(())
    }

    #[test]
    fn test_select_emoji_font_skips_family_without_glyph() {
        let db = db_with_bundled_fonts();

        let ibm_plex_sans = db
            .query(&usvg::fontdb::Query {
                families: &[usvg::fontdb::Family::Name("IBM Plex Sans")],
                weight: usvg::fontdb::Weight(400),
                stretch: usvg::fontdb::Stretch::Normal,
                style: usvg::fontdb::Style::Normal,
            })
            .unwrap();
        let lilex = db
            .query(&usvg::fontdb::Query {
                families: &[usvg::fontdb::Family::Name("Lilex")],
                weight: usvg::fontdb::Weight(400),
                stretch: usvg::fontdb::Stretch::Normal,
                style: usvg::fontdb::Style::Normal,
            })
            .unwrap();
        let selected = select_emoji_font('│', &[], &db, &["IBM Plex Sans", "Lilex"]).unwrap();

        assert_eq!(selected, lilex);
        assert!(!font_has_char(&db, ibm_plex_sans, '│'));
        assert!(font_has_char(&db, selected, '│'));
    }

    #[test]
    fn fix_generic_font_families_monospace_resolves_to_lilex() {
        let mut db = db_with_bundled_fonts();
        fix_generic_font_families(&mut db);

        let query = Query {
            families: &[Family::Monospace],
            ..Default::default()
        };
        let id = db.query(&query).expect("Monospace should resolve");
        let face = db.face(id).expect("Face should exist");
        assert!(
            face.families.iter().any(|(name, _)| name.contains("Lilex")),
            "Monospace should map to Lilex, got {:?}",
            face.families
        );
    }
}
