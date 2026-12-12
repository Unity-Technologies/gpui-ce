use crate::{DevicePixels, Pixels, Result, SharedString, Size, size};
use gpui_util::ResultExt;
use smallvec::SmallVec;

use image::{Delay, EncodableLayout, Frame};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    fmt,
    hash::Hash,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
};

/// A read-only source of files that the app can load by path, such as a directory or a bundle.
///
/// Prefer [`AssetRegistry`] when you control the entries: it can hold preloaded bytes as well as
/// on-demand loaders. An `AssetSource` is useful when the source already owns the path lookup.
/// It converts into an [`AssetRegistry`] with `From`, and
/// [`crate::Application::with_assets`] accepts that conversion. The converted registry loads
/// each file on demand.
pub trait AssetSource: 'static + Send + Sync {
    /// Returns the bytes of the file at `path`, or `None` if there is no such file.
    ///
    /// The paths are the ones that [`AssetSource::list`] returns.
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>>;

    /// Returns the paths of the assets under `path`. Pass `""` to list all of them.
    ///
    /// Each returned path is one that [`AssetSource::load`] accepts.
    fn list(&self, path: &str) -> Result<Vec<SharedString>>;

    /// Lists the assets now and loads each one as the iterator advances.
    ///
    /// It calls `list("")`, yields each successful load as an [`AssetEntry::PreLoaded`], and
    /// skips paths that fail or are missing. Pass the result to [`AssetRegistry::extend`].
    fn iter_preloaded(&self) -> Box<dyn Iterator<Item = (SharedString, AssetEntry)> + '_> {
        let paths = self.list("").unwrap_or_default();
        let iter = paths.into_iter().filter_map(move |path| {
            let entry = AssetEntry::from(self.load(&path).ok().flatten()?);
            Some((path, entry))
        });
        Box::new(iter)
    }

    /// Yields one [`AssetEntry::OnDemand`] per path. Each entry calls [`AssetSource::load`] on this
    /// source when the asset is requested.
    ///
    /// Nothing is read until an asset is requested, and each request reads the file again. A failed
    /// load is logged and reported as `None`. Pass the result to [`AssetRegistry::extend`].
    fn iter_ondemand(self: Arc<Self>) -> Box<dyn Iterator<Item = (SharedString, AssetEntry)>> {
        use gpui_util::ResultExt;
        let paths = self.list("").unwrap_or_default();
        let iter = paths.into_iter().map(move |path| {
            // constructing OnDemand for loading assets from shared:Arc only when they are requested
            let entry = AssetEntry::from({
                let source = self.clone();
                let path = path.clone();
                move || source.load(path.as_str()).log_err().flatten()
            });
            (path, entry)
        });
        Box::new(iter)
    }
}

impl AssetSource for () {
    fn load(&self, _path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        Ok(None)
    }

    fn list(&self, _path: &str) -> Result<Vec<SharedString>> {
        Ok(vec![])
    }
}

/// The bytes of one asset. `Cow::Borrowed` for data compiled into the binary, and `Cow::Owned` for
/// data read at runtime.
pub type AssetData = Cow<'static, [u8]>;
/// A callback that produces an asset's bytes when the asset is requested, or `None` if it can't.
///
/// The cache may call it from a worker thread, so the closure and everything it captures must be
/// `Send` and `Sync`.
pub type FnAssetLoader = Arc<dyn Fn() -> Option<AssetData> + 'static + Send + Sync>;
/// One asset in the [`AssetRegistry`]: its bytes, or a loader that produces them on request.
///
/// `Cow<'static, [u8]>` converts into the `PreLoaded` variant, and a closure that returns
/// `Option<AssetData>` converts into `OnDemand`.
pub enum AssetEntry {
    /// The bytes are ready now: static data compiled into the binary, or a file that was already
    /// read. The registry returns them without copying.
    PreLoaded(AssetData),
    /// The bytes come from a loader that runs on every [`AssetRegistry::load`]. The registry does
    /// not cache the result, so the loader decides whether to read the disk again.
    OnDemand(FnAssetLoader),
}
impl From<AssetData> for AssetEntry {
    fn from(value: AssetData) -> Self {
        Self::PreLoaded(value)
    }
}
impl<F> From<F> for AssetEntry
where
    F: Fn() -> Option<AssetData> + 'static + Send + Sync,
{
    fn from(value: F) -> Self {
        Self::OnDemand(Arc::new(value))
    }
}

/// Returned when a path is already registered in an [`AssetRegistry`]. It holds the duplicated path.
#[derive(thiserror::Error, Debug)]
#[error("An asset with the pathkey {0:?} already exists")]
pub struct DuplicateAssetPath(SharedString);

/// The named assets that the app loads by path, such as images, SVGs and fonts.
///
/// Set the registry with [`crate::Application::with_assets`] and read it with
/// [`crate::App::assets`]. Paths are exact lookup keys such as `"icons/star.svg"`; the registry
/// does not resolve them against the filesystem.
/// Each path has one [`AssetEntry`] and can be registered only once. Build a registry with
/// [`AssetRegistry::insert`], [`AssetRegistry::extend`] or `collect()`, or convert an
/// [`AssetSource`].
#[derive(Default)]
pub struct AssetRegistry {
    entries: BTreeMap<SharedString, AssetEntry>,
}

impl<T: AssetSource + 'static> From<T> for AssetRegistry {
    fn from(value: T) -> Self {
        let shared: Arc<dyn AssetSource> = Arc::new(value);
        Self::from(shared)
    }
}

/// Converts the provided [`AssetSource`] into a fresh [`AssetRegistry`] where all entries in
/// the asset source are loaded [OnDemand](AssetEntry::OnDemand) via [`AssetSource::iter_ondemand`].
impl From<Arc<dyn AssetSource>> for AssetRegistry {
    fn from(value: Arc<dyn AssetSource>) -> Self {
        let mut assets = Self::default();
        let _ = assets.extend(value.iter_ondemand());
        assets
    }
}

impl<KeyType, ValueType> FromIterator<(KeyType, ValueType)> for AssetRegistry
where
    KeyType: AsRef<str>,
    ValueType: Into<AssetEntry>,
{
    fn from_iter<T: IntoIterator<Item = (KeyType, ValueType)>>(iter: T) -> Self {
        iter.into_iter()
            .fold(Self::default(), |mut assets, (key, value)| {
                assets.insert(key.as_ref(), value).log_err();
                assets
            })
    }
}

impl AssetRegistry {
    /// Adds the asset at `path`.
    ///
    /// The asset can be `Cow::Borrowed(&'static [u8])` for static bytes, `Cow::Owned(Vec<u8>)` for
    /// bytes you already have, or a closure that returns them on demand (see [`FnAssetLoader`]).
    ///
    /// # Errors
    ///
    /// Returns [`DuplicateAssetPath`] if `path` is already registered. The existing entry is kept.
    ///
    /// # Examples
    ///
    /// ```
    /// # use gpui::*;
    /// # use std::borrow::Cow;
    /// let mut assets = AssetRegistry::default();
    /// assets
    ///     .insert(
    ///         "icons/star.svg",
    ///         Cow::Borrowed(
    ///             &b"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 8 8\"><rect width=\"8\" height=\"8\"/></svg>"[..],
    ///         ),
    ///     )
    ///     .unwrap();
    ///
    /// assert!(assets.load("icons/star.svg").is_some());
    /// assert!(assets.load("icons/missing.svg").is_none());
    /// assert!(assets.insert("icons/star.svg", Cow::Borrowed(&b""[..])).is_err());
    /// ```
    pub fn insert(
        &mut self,
        path: impl Into<SharedString>,
        asset: impl Into<AssetEntry>,
    ) -> Result<(), DuplicateAssetPath> {
        let path = path.into();
        if self.entries.contains_key(&path) {
            return Err(DuplicateAssetPath(path));
        }
        self.entries.insert(path, asset.into());
        Ok(())
    }

    /// Returns the bytes at `path`, or `None` if the path isn't registered.
    ///
    /// Preloaded entries are returned as [`Cow::Borrowed`] with no copy. An on-demand entry runs its
    /// loader on each call, so the bytes may be read from disk again. An on-demand loader that
    /// returns `None` makes this return `None` too.
    pub fn load<'this>(&'this self, path: impl AsRef<str>) -> Option<Cow<'this, [u8]>> {
        match self.entries.get(path.as_ref())? {
            AssetEntry::PreLoaded(Cow::Borrowed(data)) => Some(Cow::Borrowed(data)),
            AssetEntry::PreLoaded(Cow::Owned(data)) => Some(Cow::Borrowed(data.as_bytes())),
            AssetEntry::OnDemand(loader) => loader(),
        }
    }

    /// Adds each `(path, entry)` pair in order.
    ///
    /// # Errors
    ///
    /// Returns the [`DuplicateAssetPath`] of every pair whose path was already registered, in
    /// order. The other pairs are still added, and each duplicate is logged.
    pub fn extend<IterType, KeyType, EntryType>(
        &mut self,
        into_iter: IterType,
    ) -> Result<(), Vec<DuplicateAssetPath>>
    where
        IterType: IntoIterator<Item = (KeyType, EntryType)>,
        KeyType: AsRef<str>,
        EntryType: Into<AssetEntry>,
    {
        let mut result = Ok(());
        for (path_key, into_entry) in into_iter.into_iter() {
            if let Err(err) = self.insert(path_key.as_ref(), into_entry.into()) {
                gpui_util::log_err(&err);
                result = Err({
                    let mut errs: Vec<DuplicateAssetPath> = result.err().unwrap_or_default();
                    errs.push(err);
                    errs
                });
            }
        }
        result
    }

    /// Yields every file in a [`RustEmbed`](rust_embed::RustEmbed) folder as a preloaded entry.
    ///
    /// `T` is a type that derives `RustEmbed` for a folder. Each path is the file name relative to
    /// that folder. Pass the iterator to [`AssetRegistry::extend`]. This needs the
    /// `embedded-assets` feature of gpui, which also brings in the `rust-embed` crate.
    #[cfg(feature = "embedded-assets")]
    pub fn iter_embed<T: rust_embed::RustEmbed>()
    -> impl Iterator<Item = (Cow<'static, str>, AssetEntry)> + 'static {
        T::iter().filter_map(|path| {
            let file = T::get(path.as_ref())?;
            Some((path, AssetEntry::PreLoaded(file.data)))
        })
    }
}

/// Identifies a [`RenderImage`]. [`RenderImage::new`] gives each image a new ID, so two images
/// never share one. The wrapped `usize` is the counter value that identifies the image.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct ImageId(pub usize);

#[derive(PartialEq, Eq, Hash, Clone)]
#[expect(missing_docs)]
pub struct RenderImageParams {
    pub image_id: ImageId,
    pub frame_index: usize,
    /// How many times the frame was halved before upload; `0` is the frame as decoded.
    ///
    /// The atlas has no mipmaps and samples bilinearly, so drawing an image far below its
    /// pixel size skips most of its pixels and aliases. `Window::paint_image` uploads a
    /// box-filtered copy instead (see [`image_downscale_level`]).
    pub downscale_level: u8,
}

/// The number of halvings that bring an image of `source` pixels to within 2x of the
/// `target_width` x `target_height` device pixels it is drawn at, without dropping below them.
///
/// Bilinear sampling reads 2x2 texels per pixel, so it only averages every source pixel
/// while the source is at most twice the drawn size. A whole number of halvings (like a mip
/// chain) keeps the variants of one image down to a handful, however the draw size changes
/// during a resize or animation. The smaller of the two axis ratios decides, so neither
/// axis is ever magnified.
pub(crate) fn image_downscale_level(
    source: Size<DevicePixels>,
    target_width: f32,
    target_height: f32,
) -> u8 {
    if !(target_width > 0.0 && target_height > 0.0) {
        return 0;
    }
    let ratio = (source.width.0 as f32 / target_width).min(source.height.0 as f32 / target_height);
    if ratio < 2.0 {
        return 0;
    }
    (ratio.log2().floor() as u8).min(max_image_downscale_level(source))
}

/// The most halvings `source` allows before one side reaches a single pixel.
pub(crate) fn max_image_downscale_level(source: Size<DevicePixels>) -> u8 {
    let longest = source.width.0.max(source.height.0).max(1) as u32;
    longest.ilog2() as u8
}

/// The size of `source` after `level` halvings, rounding up so no side reaches zero.
pub(crate) fn downscaled_image_size(source: Size<DevicePixels>, level: u8) -> Size<DevicePixels> {
    let halve = |side: i32| (0..level).fold(side.max(1) as u32, |side, _| side.div_ceil(2)) as i32;
    size(
        DevicePixels(halve(source.width.0)),
        DevicePixels(halve(source.height.0)),
    )
}

/// Halves straight-alpha BGRA pixels `level` times with a 2x2 box filter.
///
/// Colors are weighted by alpha, so the color of a transparent pixel (often black) does not
/// darken the edge of an opaque one. An odd last row or column averages only the pixels it has.
pub(crate) fn downscale_bgra(bytes: &[u8], source: Size<DevicePixels>, level: u8) -> Vec<u8> {
    let mut width = source.width.0.max(0) as usize;
    let mut height = source.height.0.max(0) as usize;
    let mut pixels = Cow::Borrowed(bytes);
    for _ in 0..level {
        if width <= 1 && height <= 1 {
            break;
        }
        let half_width = width.div_ceil(2);
        let half_height = height.div_ceil(2);
        let mut half = vec![0u8; half_width * half_height * 4];
        for y in 0..half_height {
            for x in 0..half_width {
                let mut color = [0u32; 3];
                let mut alpha = 0u32;
                let mut count = 0u32;
                for source_y in (2 * y)..(2 * y + 2).min(height) {
                    for source_x in (2 * x)..(2 * x + 2).min(width) {
                        let pixel = &pixels[(source_y * width + source_x) * 4..][..4];
                        let a = u32::from(pixel[3]);
                        for (sum, channel) in color.iter_mut().zip(&pixel[..3]) {
                            *sum += u32::from(*channel) * a;
                        }
                        alpha += a;
                        count += 1;
                    }
                }
                let out = &mut half[(y * half_width + x) * 4..][..4];
                for (channel, sum) in out.iter_mut().zip(color) {
                    *channel = (sum + alpha / 2).checked_div(alpha).unwrap_or(0) as u8;
                }
                out[3] = ((alpha + count / 2) / count) as u8;
            }
        }
        pixels = Cow::Owned(half);
        width = half_width;
        height = half_height;
    }
    pixels.into_owned()
}

/// A decoded image: one or more frames of BGRA pixels, ready to draw.
///
/// Create one with [`RenderImage::new`]. Two images are equal when their [`ImageId`]s are equal.
/// Still images have one frame. Animated images have one frame per step of the animation.
pub struct RenderImage {
    /// The ID that identifies this image. See [`ImageId`].
    pub id: ImageId,
    /// The scale factor of this image on render.
    pub(crate) scale_factor: f32,
    data: SmallVec<[Frame; 1]>,
}

impl PartialEq for RenderImage {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for RenderImage {}

impl RenderImage {
    /// Creates an image from decoded frames, with a new [`ImageId`].
    ///
    /// The frames are moved in, not copied. Pass a `SmallVec<[Frame; 1]>`, or anything that converts
    /// into one, such as a `Vec<Frame>`.
    /// Store the pixels in BGRA channel order, even though the frame buffer uses the `Rgba` type.
    ///
    /// # Examples
    ///
    /// ```
    /// # use gpui::*;
    /// use image::{Frame, ImageBuffer, Rgba};
    ///
    /// let pixels = ImageBuffer::from_pixel(2, 3, Rgba([0u8, 0, 255, 255]));
    /// let image = RenderImage::new(vec![Frame::new(pixels)]);
    ///
    /// assert_eq!(image.frame_count(), 1);
    /// assert_eq!(image.as_bytes(0).map(|bytes| bytes.len()), Some(2 * 3 * 4));
    /// ```
    pub fn new(data: impl Into<SmallVec<[Frame; 1]>>) -> Self {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

        Self {
            id: ImageId(NEXT_ID.fetch_add(1, SeqCst)),
            scale_factor: 1.0,
            data: data.into(),
        }
    }

    /// Returns the pixels of frame `frame_index` as BGRA bytes, four per pixel, with rows packed and
    /// no padding.
    ///
    /// Returns `None` if there is no such frame.
    pub fn as_bytes(&self, frame_index: usize) -> Option<&[u8]> {
        self.data
            .get(frame_index)
            .map(|frame| frame.buffer().as_raw().as_slice())
    }

    /// Returns the size of frame `frame_index` in device pixels. Returns zero for a missing frame.
    pub fn size(&self, frame_index: usize) -> Size<DevicePixels> {
        self.data
            .get(frame_index)
            .map(|frame| {
                let (width, height) = frame.buffer().dimensions();
                size(width.into(), height.into())
            })
            .unwrap_or_default()
    }

    /// Get the size of this image, in pixels for display, adjusted for the scale factor.
    pub(crate) fn render_size(&self, frame_index: usize) -> Size<Pixels> {
        self.size(frame_index)
            .map(|v| (v.0 as f32 / self.scale_factor).into())
    }

    /// Returns how long to show frame `frame_index` before the next one. Returns 100 ms for a
    /// missing frame.
    pub fn delay(&self, frame_index: usize) -> Delay {
        self.data
            .get(frame_index)
            .map(|frame| frame.delay())
            .unwrap_or(Delay::from_numer_denom_ms(100, 1))
    }

    /// Returns the number of frames. A still image has one. A GIF or animated WebP has one per frame.
    pub fn frame_count(&self) -> usize {
        self.data.len()
    }
}

impl fmt::Debug for RenderImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImageData")
            .field("id", &self.id)
            .field("size", &self.data.first().map(|f| f.buffer().dimensions()))
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smallvec::SmallVec;

    #[test]
    fn empty_render_image_does_not_panic() {
        let image = RenderImage::new(SmallVec::new());
        assert_eq!(image.frame_count(), 0);
        assert_eq!(image.size(0), Size::default());
        assert_eq!(image.as_bytes(0), None);
        assert_eq!(image.render_size(0), Size::default());
        assert_eq!(image.delay(0), Delay::from_numer_denom_ms(100, 1));
        let _ = format!("{image:?}");
    }

    fn example_assets() -> Vec<(&'static str, AssetData)> {
        vec![
            ("asset0", Cow::Owned(vec![0u8])),
            ("asset1", Cow::Owned(vec![1u8])),
            ("asset2", Cow::Owned(vec![2u8])),
            ("asset3", Cow::Owned(vec![3u8])),
        ]
    }

    fn test_load_from(registry: &AssetRegistry) {
        for (key, value) in example_assets() {
            let loaded = registry.load(key).map(|cow| cow.to_vec());
            assert_eq!(loaded, Some(value.to_vec()));
        }
    }

    struct StubAssetSource;
    impl AssetSource for StubAssetSource {
        fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
            for (key, data) in example_assets() {
                if key == path {
                    return Ok(Some(data));
                }
            }
            unimplemented!()
        }

        fn list(&self, _path: &str) -> Result<Vec<SharedString>> {
            Ok(example_assets()
                .into_iter()
                .map(|(key, _)| key.into())
                .collect())
        }
    }

    #[test]
    fn test_from_assetsource() {
        let assets = AssetRegistry::from(StubAssetSource);
        test_load_from(&assets);
    }

    #[test]
    fn test_from_arc_assetsource() {
        let arc: Arc<dyn AssetSource> = Arc::new(StubAssetSource);
        let assets = AssetRegistry::from(arc);
        test_load_from(&assets);
    }

    #[test]
    fn test_fromiter_assetdata() {
        let assets = AssetRegistry::from_iter(example_assets());
        test_load_from(&assets);
    }

    #[test]
    fn test_fromiter_assetentry() {
        let assets = AssetRegistry::from_iter(
            example_assets()
                .into_iter()
                .map(|(key, value)| (key, AssetEntry::from(value)))
                .chain(std::iter::once((
                    "asset6",
                    AssetEntry::OnDemand(Arc::new(|| Some(AssetData::Owned(vec![6u8])))),
                ))),
        );
        test_load_from(&assets);
        assert_eq!(
            assets.load("asset6").map(|cow| cow.to_vec()),
            Some(vec![6u8])
        );
    }

    #[test]
    fn test_insert() {
        let mut assets = AssetRegistry::default();
        for (key, value) in example_assets() {
            let result = assets.insert(key, value);
            assert!(result.is_ok());
        }
        test_load_from(&assets);
    }

    #[test]
    fn test_extend() {
        let mut assets = AssetRegistry::default();
        let result = assets.extend(
            example_assets()
                .into_iter()
                .map(|(key, value)| (key, AssetEntry::PreLoaded(value))),
        );
        assert!(result.is_ok());
        test_load_from(&assets);
    }

    #[test]
    fn test_extend_assetsource_preloaded() {
        let mut assets = AssetRegistry::default();
        let result = assets.extend(StubAssetSource.iter_preloaded());
        assert!(result.is_ok());
        test_load_from(&assets);
    }

    #[test]
    fn test_extend_assetsource_ondemand() {
        let mut assets = AssetRegistry::default();
        let result = assets.extend(Arc::new(StubAssetSource).iter_ondemand());
        assert!(result.is_ok());
        test_load_from(&assets);
    }

    fn device_size(width: i32, height: i32) -> Size<DevicePixels> {
        size(DevicePixels(width), DevicePixels(height))
    }

    #[test]
    fn downscale_level_brings_the_source_within_twice_the_draw_size() {
        let badge = device_size(512, 512);
        // 32px at 100%, 125%, 150% and 200% scale.
        assert_eq!(image_downscale_level(badge, 32.0, 32.0), 4);
        assert_eq!(image_downscale_level(badge, 40.0, 40.0), 3);
        assert_eq!(image_downscale_level(badge, 48.0, 48.0), 3);
        assert_eq!(image_downscale_level(badge, 64.0, 64.0), 3);
        for target in [24.0_f32, 32.0, 40.0, 48.0, 64.0, 100.0, 255.0] {
            let level = image_downscale_level(badge, target, target);
            let side = downscaled_image_size(badge, level).width.0 as f32;
            assert!(
                side >= target && side < 2.0 * target,
                "{target}px: level {level} gives {side}px"
            );
        }
    }

    #[test]
    fn downscale_level_leaves_images_at_or_near_their_size_alone() {
        let image = device_size(200, 100);
        assert_eq!(image_downscale_level(image, 200.0, 100.0), 0);
        assert_eq!(image_downscale_level(image, 101.0, 51.0), 0);
        assert_eq!(image_downscale_level(image, 400.0, 200.0), 0);
        assert_eq!(image_downscale_level(image, 0.0, 0.0), 0);
        assert_eq!(image_downscale_level(image, f32::NAN, 10.0), 0);
        assert_eq!(image_downscale_level(device_size(0, 0), 10.0, 10.0), 0);
    }

    #[test]
    fn downscale_level_follows_the_less_shrunk_axis() {
        // Squashed to a quarter of the width but only half the height: one halving, so the
        // height is never magnified.
        assert_eq!(
            image_downscale_level(device_size(400, 400), 100.0, 200.0),
            1
        );
    }

    #[test]
    fn downscale_level_stops_at_one_pixel() {
        let image = device_size(8, 2);
        assert_eq!(max_image_downscale_level(image), 3);
        assert_eq!(image_downscale_level(image, 0.01, 0.01), 3);
        assert_eq!(downscaled_image_size(image, 3), device_size(1, 1));
    }

    #[test]
    fn downscaled_size_rounds_odd_sides_up() {
        assert_eq!(
            downscaled_image_size(device_size(5, 3), 1),
            device_size(3, 2)
        );
        assert_eq!(
            downscaled_image_size(device_size(5, 3), 2),
            device_size(2, 1)
        );
    }

    #[test]
    fn downscale_averages_every_source_pixel() {
        // A 1px checkerboard aliases to a solid color under point or bilinear sampling at
        // 4:1; a box filter gives the true average grey.
        let mut bytes = Vec::new();
        for y in 0..4 {
            for x in 0..4 {
                let value = if (x + y) % 2 == 0 { 255 } else { 0 };
                bytes.extend_from_slice(&[value, value, value, 255]);
            }
        }
        let out = downscale_bgra(&bytes, device_size(4, 4), 2);
        assert_eq!(out, vec![128, 128, 128, 255]);
    }

    #[test]
    fn downscale_weights_color_by_alpha() {
        // An opaque red pixel next to transparent black ones stays red, at a quarter of the
        // alpha, instead of darkening toward black. Pixels are BGRA.
        let bytes = [
            0, 0, 255, 255, //
            0, 0, 0, 0, //
            0, 0, 0, 0, //
            0, 0, 0, 0,
        ];
        assert_eq!(
            downscale_bgra(&bytes, device_size(2, 2), 1),
            vec![0, 0, 255, 64]
        );
        assert_eq!(
            downscale_bgra(&[0; 16], device_size(2, 2), 1),
            vec![0, 0, 0, 0]
        );
    }

    #[test]
    fn downscale_averages_only_the_pixels_an_odd_edge_has() {
        // 3x1: the second output pixel covers one source pixel, not a phantom black one.
        let bytes = [
            10, 20, 30, 255, //
            30, 40, 50, 255, //
            200, 100, 50, 255,
        ];
        assert_eq!(
            downscale_bgra(&bytes, device_size(3, 1), 1),
            vec![20, 30, 40, 255, 200, 100, 50, 255]
        );
    }
}
