use crate::{DevicePixels, Pixels, Result, SharedString, Size, size};
use smallvec::SmallVec;

use image::{Delay, Frame};
use std::{
    borrow::Cow,
    fmt,
    hash::Hash,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
};

/// A source of assets for this app to use.
pub trait AssetSource: 'static + Send + Sync {
    /// Load the given asset from the source path.
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>>;

    /// List the assets at the given path.
    fn list(&self, path: &str) -> Result<Vec<SharedString>>;
}

impl AssetSource for () {
    fn load(&self, _path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        Ok(None)
    }

    fn list(&self, _path: &str) -> Result<Vec<SharedString>> {
        Ok(vec![])
    }
}

/// A unique identifier for the image cache
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct ImageId(pub usize);

#[derive(PartialEq, Eq, Hash, Clone)]
pub(crate) struct RenderImageParams {
    pub(crate) image_id: ImageId,
    pub(crate) frame_index: usize,
}

/// A cached and processed image, in BGRA format
pub struct RenderImage {
    /// The ID associated with this image
    pub id: ImageId,
    /// The scale factor of this image on render.
    pub(crate) scale_factor: f32,
    frames: Option<SmallVec<[Frame; 1]>>,
    sizes: SmallVec<[Size<DevicePixels>; 1]>,
    delays: SmallVec<[Delay; 1]>,
    loader: Option<Arc<dyn Fn(usize) -> Vec<u8> + Send + Sync>>,
}

impl PartialEq for RenderImage {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for RenderImage {}

impl RenderImage {
    /// Create a new image from the given data.
    pub fn new(data: impl Into<SmallVec<[Frame; 1]>>) -> Self {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let data = data.into();
        let sizes = data
            .iter()
            .map(|frame| {
                let (width, height) = frame.buffer().dimensions();
                size(width.into(), height.into())
            })
            .collect();
        let delays = data.iter().map(|frame| frame.delay()).collect();
        Self {
            id: ImageId(NEXT_ID.fetch_add(1, SeqCst)),
            scale_factor: 1.0,
            frames: Some(data),
            sizes,
            delays,
            loader: None,
        }
    }

    #[allow(missing_docs)]
    pub fn new_reloadable(
        data: impl Into<SmallVec<[Frame; 1]>>,
        loader: impl Fn(usize) -> Vec<u8> + Send + Sync + 'static,
    ) -> Self {
        let mut image = Self::new(data);
        image.loader = Some(Arc::new(loader));
        image
    }

    #[allow(missing_docs)]
    pub fn discard_pixels(&mut self) {
        if self.loader.is_some() {
            self.frames = None;
        }
    }

    #[allow(missing_docs)]
    pub fn retained_pixel_bytes(&self) -> usize {
        self.frames.as_ref().map_or(0, |frames| {
            frames
                .iter()
                .map(|frame| frame.buffer().as_raw().len())
                .sum()
        })
    }

    #[allow(missing_docs)]
    pub fn reload_bytes(&self, frame_index: usize) -> Option<Vec<u8>> {
        if let Some(frames) = &self.frames {
            return frames
                .get(frame_index)
                .map(|frame| frame.buffer().as_raw().to_vec());
        }
        self.loader.as_ref().map(|loader| loader(frame_index))
    }

    /// Convert this image into a byte slice.
    pub fn as_bytes(&self, frame_index: usize) -> Option<&[u8]> {
        self.frames
            .as_ref()?
            .get(frame_index)
            .map(|frame| frame.buffer().as_raw().as_slice())
    }

    /// Get the size of this image, in pixels.
    pub fn size(&self, frame_index: usize) -> Size<DevicePixels> {
        self.sizes[frame_index]
    }

    /// Get the size of this image, in pixels for display, adjusted for the scale factor.
    pub(crate) fn render_size(&self, frame_index: usize) -> Size<Pixels> {
        self.size(frame_index)
            .map(|v| (v.0 as f32 / self.scale_factor).into())
    }

    /// Get the delay of this frame from the previous
    pub fn delay(&self, frame_index: usize) -> Delay {
        self.delays[frame_index]
    }

    /// Get the number of frames for this image.
    pub fn frame_count(&self) -> usize {
        self.sizes.len()
    }
}

impl fmt::Debug for RenderImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImageData")
            .field("id", &self.id)
            .field("size", &self.size(0))
            .finish()
    }
}
