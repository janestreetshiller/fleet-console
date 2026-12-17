use crate::{
    Bounds, DevicePixels, Font, FontFallbacks, FontFeatures, FontId, FontMetrics, FontRun,
    FontStyle, FontWeight, GlyphId, LineLayout, Pixels, PlatformTextSystem, Point,
    RenderGlyphParams, Result, SUBPIXEL_VARIANTS_X, ShapedGlyph, ShapedRun, SharedString, Size,
    point, px, size, swap_rgba_pa_to_bgra,
};
use anyhow::anyhow;
use cocoa::appkit::CGFloat;
use collections::HashMap;
use core_foundation::{
    attributed_string::CFMutableAttributedString,
    base::{CFRange, TCFType, kCFAllocatorDefault},
    number::CFNumber,
    string::{CFString, CFStringCreateWithCharacters},
};
use core_graphics::{
    base::{CGGlyph, kCGImageAlphaPremultipliedLast},
    color_space::CGColorSpace,
    context::{CGContext, CGTextDrawingMode},
    display::CGPoint,
};
use core_text::{
    font::CTFont,
    font_descriptor::{
        SymbolicTraitAccessors, kCTFontSlantTrait, kCTFontSymbolicTrait, kCTFontWeightTrait,
        kCTFontWidthTrait,
    },
    line::CTLine,
    string_attributes::kCTFontAttributeName,
};
use font_kit::{
    family_handle::FamilyHandle,
    font::Font as FontKitFont,
    handle::Handle,
    hinting::HintingOptions,
    metrics::Metrics,
    properties::{Style as FontkitStyle, Weight as FontkitWeight},
    source::SystemSource,
    sources::mem::MemSource,
};
use objc2_app_kit::{
    NSFont, NSFontDescriptorSymbolicTraits, NSFontDescriptorSystemDesignSerif, NSFontWeightRegular,
};
use parking_lot::{RwLock, RwLockUpgradableReadGuard};
use pathfinder_geometry::{
    rect::{RectF, RectI},
    transform2d::Transform2F,
    vector::{Vector2F, Vector2I},
};
use smallvec::SmallVec;
use std::{borrow::Cow, char, convert::TryFrom, sync::Arc};

use super::open_type::apply_features_and_fallbacks;

#[allow(non_upper_case_globals)]
const kCGImageAlphaOnly: u32 = 7;

fn native_system_mono_font() -> FontKitFont {
    objc::rc::autoreleasepool(|| {
        // Match Source's AppKit factory, including its native descriptor. A
        // family lookup cannot establish that Apple's hidden face was selected.
        let font = NSFont::monospacedSystemFontOfSize_weight(14.0, unsafe { NSFontWeightRegular });
        // NSFont and CTFont are toll-free bridged. Retain this borrowed pointer
        // before the AppKit owner and autorelease pool are released.
        let native = unsafe { CTFont::wrap_under_get_rule((&*font as *const NSFont).cast()) };
        unsafe { FontKitFont::from_core_text_font_no_path(native) }
    })
}

fn native_system_serif_font(italic: bool) -> Result<FontKitFont> {
    objc::rc::autoreleasepool(|| {
        // Match Source's system(.regular, design: .serif).italic() factory.
        // Retain the native descriptor: a family lookup or synthetic slant
        // would lose AppKit's hidden design and its actual italic face.
        let system = NSFont::systemFontOfSize_weight(52.0, unsafe { NSFontWeightRegular });
        let design = system
            .fontDescriptor()
            .fontDescriptorWithDesign(unsafe { NSFontDescriptorSystemDesignSerif })
            .ok_or_else(|| anyhow!("AppKit system serif design unavailable"))?;
        let descriptor = if italic {
            design.fontDescriptorWithSymbolicTraits(
                design.symbolicTraits() | NSFontDescriptorSymbolicTraits::TraitItalic,
            )
        } else {
            design
        };
        let face = NSFont::fontWithDescriptor_size(&descriptor, 52.0)
            .ok_or_else(|| anyhow!("AppKit system serif face unavailable"))?;
        // NSFont/CTFont are toll-free bridged; retain before releasing AppKit
        // ownership and the autorelease pool, exactly as the mono factory.
        let native = unsafe { CTFont::wrap_under_get_rule((&*face as *const NSFont).cast()) };
        anyhow::ensure!(
            native.symbolic_traits().is_italic() == italic,
            "AppKit system serif returned a different italic trait"
        );
        Ok(unsafe { FontKitFont::from_core_text_font_no_path(native) })
    })
}

pub(crate) struct MacTextSystem(RwLock<MacTextSystemState>);

#[derive(Clone, PartialEq, Eq, Hash)]
struct FontKey {
    font_family: SharedString,
    font_features: FontFeatures,
    font_fallbacks: Option<FontFallbacks>,
}

struct MacTextSystemState {
    memory_source: MemSource,
    system_source: SystemSource,
    fonts: Vec<FontKitFont>,
    font_selections: HashMap<Font, FontId>,
    font_ids_by_postscript_name: HashMap<String, FontId>,
    font_ids_by_font_key: HashMap<FontKey, SmallVec<[FontId; 4]>>,
    postscript_names_by_font_id: HashMap<FontId, String>,
    source_offsets_scratch: Vec<usize>,
    utf16_scratch: Vec<u16>,
}

impl MacTextSystem {
    pub(crate) fn new() -> Self {
        Self(RwLock::new(MacTextSystemState {
            memory_source: MemSource::empty(),
            system_source: SystemSource::new(),
            fonts: Vec::new(),
            font_selections: HashMap::default(),
            font_ids_by_postscript_name: HashMap::default(),
            font_ids_by_font_key: HashMap::default(),
            postscript_names_by_font_id: HashMap::default(),
            source_offsets_scratch: Vec::new(),
            utf16_scratch: Vec::new(),
        }))
    }
}

impl Default for MacTextSystem {
    fn default() -> Self {
        Self::new()
    }
}

impl PlatformTextSystem for MacTextSystem {
    fn add_fonts(&self, fonts: Vec<Cow<'static, [u8]>>) -> Result<()> {
        self.0.write().add_fonts(fonts)
    }

    fn all_font_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        let collection = core_text::font_collection::create_for_all_families();
        let Some(descriptors) = collection.get_descriptors() else {
            return names;
        };
        for descriptor in descriptors.into_iter() {
            names.extend(lenient_font_attributes::family_name(&descriptor));
        }
        if let Ok(fonts_in_memory) = self.0.read().memory_source.all_families() {
            names.extend(fonts_in_memory);
        }
        names
    }

    fn font_id(&self, font: &Font) -> Result<FontId> {
        if font.family.as_ref() == ".OurosSystemSerif" {
            anyhow::ensure!(
                matches!(font.style, FontStyle::Normal | FontStyle::Italic)
                    && font.weight == FontWeight::NORMAL,
                "Ouros system serif supports only actual AppKit regular normal/italic faces"
            );
        }
        let lock = self.0.upgradable_read();
        if let Some(font_id) = lock.font_selections.get(font) {
            Ok(*font_id)
        } else {
            let mut lock = RwLockUpgradableReadGuard::upgrade(lock);
            let font_key = FontKey {
                font_family: font.family.clone(),
                font_features: font.features.clone(),
                font_fallbacks: font.fallbacks.clone(),
            };
            let candidates = if let Some(font_ids) = lock.font_ids_by_font_key.get(&font_key) {
                font_ids.as_slice()
            } else {
                let font_ids =
                    lock.load_family(&font.family, &font.features, font.fallbacks.as_ref())?;
                lock.font_ids_by_font_key.insert(font_key.clone(), font_ids);
                lock.font_ids_by_font_key[&font_key].as_ref()
            };

            let candidate_properties = candidates
                .iter()
                .map(|font_id| lock.fonts[font_id.0].properties())
                .collect::<SmallVec<[_; 4]>>();

            let ix = font_kit::matching::find_best_match(
                &candidate_properties,
                &font_kit::properties::Properties {
                    style: font.style.into(),
                    weight: font.weight.into(),
                    stretch: Default::default(),
                },
            )?;

            let font_id = candidates[ix];
            lock.font_selections.insert(font.clone(), font_id);
            Ok(font_id)
        }
    }

    fn font_metrics(&self, font_id: FontId) -> FontMetrics {
        self.0.read().fonts[font_id.0].metrics().into()
    }

    fn typographic_bounds(&self, font_id: FontId, glyph_id: GlyphId) -> Result<Bounds<f32>> {
        Ok(self.0.read().fonts[font_id.0]
            .typographic_bounds(glyph_id.0)?
            .into())
    }

    fn advance(&self, font_id: FontId, glyph_id: GlyphId) -> Result<Size<f32>> {
        self.0.read().advance(font_id, glyph_id)
    }

    fn glyph_for_char(&self, font_id: FontId, ch: char) -> Option<GlyphId> {
        self.0.read().glyph_for_char(font_id, ch)
    }

    fn glyph_raster_bounds(&self, params: &RenderGlyphParams) -> Result<Bounds<DevicePixels>> {
        self.0.read().raster_bounds(params)
    }

    fn rasterize_glyph(
        &self,
        glyph_id: &RenderGlyphParams,
        raster_bounds: Bounds<DevicePixels>,
    ) -> Result<(Size<DevicePixels>, Vec<u8>)> {
        self.0.read().rasterize_glyph(glyph_id, raster_bounds)
    }

    fn layout_line(&self, text: &str, font_size: Pixels, font_runs: &[FontRun]) -> LineLayout {
        self.0.write().layout_line(text, font_size, font_runs)
    }
}

impl MacTextSystemState {
    fn add_fonts(&mut self, fonts: Vec<Cow<'static, [u8]>>) -> Result<()> {
        let fonts = fonts
            .into_iter()
            .map(|bytes| match bytes {
                Cow::Borrowed(embedded_font) => {
                    let data_provider = unsafe {
                        core_graphics::data_provider::CGDataProvider::from_slice(embedded_font)
                    };
                    let font = core_graphics::font::CGFont::from_data_provider(data_provider)
                        .map_err(|()| anyhow!("Could not load an embedded font."))?;
                    let font = font_kit::loaders::core_text::Font::from_core_graphics_font(font);
                    Ok(Handle::from_native(&font))
                }
                Cow::Owned(bytes) => Ok(Handle::from_memory(Arc::new(bytes), 0)),
            })
            .collect::<Result<Vec<_>>>()?;
        self.memory_source.add_fonts(fonts.into_iter())?;
        Ok(())
    }

    fn load_family(
        &mut self,
        name: &str,
        features: &FontFeatures,
        fallbacks: Option<&FontFallbacks>,
    ) -> Result<SmallVec<[FontId; 4]>> {
        let name = crate::text_system::font_name_with_fallbacks(name, ".AppleSystemUIFont");

        let mut font_ids = SmallVec::new();
        let family = if name == ".OurosSystemMono" {
            // Native handles retain the exact CTFont and reload without any
            // family, PostScript-name, disk, or CGFont reconstruction.
            FamilyHandle::from_font_handles(
                [Handle::from_native(&native_system_mono_font())].into_iter(),
            )
        } else if name == ".OurosSystemSerif" {
            FamilyHandle::from_font_handles(
                [
                    Handle::from_native(&native_system_serif_font(false)?),
                    Handle::from_native(&native_system_serif_font(true)?),
                ]
                .into_iter(),
            )
        } else {
            self.memory_source
                .select_family_by_name(name)
                .or_else(|_| self.system_source.select_family_by_name(name))?
        };
        for font in family.fonts() {
            let mut font = font.load()?;

            apply_features_and_fallbacks(&mut font, features, fallbacks)?;
            // This block contains a precautionary fix to guard against loading fonts
            // that might cause panics due to `.unwrap()`s up the chain.
            {
                // We use the 'm' character for text measurements in various spots
                // (e.g., the editor). However, at time of writing some of those usages
                // will panic if the font has no 'm' glyph.
                //
                // Therefore, we check up front that the font has the necessary glyph.
                let has_m_glyph = font.glyph_for_char('m').is_some();

                // HACK: The 'Segoe Fluent Icons' font does not have an 'm' glyph,
                // but we need to be able to load it for rendering Windows icons in
                // the Storybook (on macOS).
                let is_segoe_fluent_icons = font.full_name() == "Segoe Fluent Icons";

                if !has_m_glyph && !is_segoe_fluent_icons {
                    // I spent far too long trying to track down why a font missing the 'm'
                    // character wasn't loading. This log statement will hopefully save
                    // someone else from suffering the same fate.
                    log::warn!(
                        "font '{}' has no 'm' character and was not loaded",
                        font.full_name()
                    );
                    continue;
                }
            }

            // We've seen a number of panics in production caused by calling font.properties()
            // which unwraps a downcast to CFNumber. This is an attempt to avoid the panic,
            // and to try and identify the incalcitrant font.
            let traits = font.native_font().all_traits();
            if unsafe {
                !(traits
                    .get(kCTFontSymbolicTrait)
                    .downcast::<CFNumber>()
                    .is_some()
                    && traits
                        .get(kCTFontWidthTrait)
                        .downcast::<CFNumber>()
                        .is_some()
                    && traits
                        .get(kCTFontWeightTrait)
                        .downcast::<CFNumber>()
                        .is_some()
                    && traits
                        .get(kCTFontSlantTrait)
                        .downcast::<CFNumber>()
                        .is_some())
            } {
                log::error!(
                    "Failed to read traits for font {:?}",
                    font.postscript_name().unwrap()
                );
                continue;
            }

            let font_id = FontId(self.fonts.len());
            font_ids.push(font_id);
            let postscript_name = font.postscript_name().unwrap();
            self.font_ids_by_postscript_name
                .insert(postscript_name.clone(), font_id);
            self.postscript_names_by_font_id
                .insert(font_id, postscript_name);
            self.fonts.push(font);
        }
        Ok(font_ids)
    }

    fn advance(&self, font_id: FontId, glyph_id: GlyphId) -> Result<Size<f32>> {
        Ok(self.fonts[font_id.0].advance(glyph_id.0)?.into())
    }

    fn glyph_for_char(&self, font_id: FontId, ch: char) -> Option<GlyphId> {
        self.fonts[font_id.0].glyph_for_char(ch).map(GlyphId)
    }

    fn id_for_native_font(&mut self, requested_font: CTFont) -> FontId {
        let postscript_name = requested_font.postscript_name();
        if let Some(font_id) = self.font_ids_by_postscript_name.get(&postscript_name) {
            *font_id
        } else {
            let font_id = FontId(self.fonts.len());
            self.font_ids_by_postscript_name
                .insert(postscript_name.clone(), font_id);
            self.postscript_names_by_font_id
                .insert(font_id, postscript_name);
            self.fonts
                .push(font_kit::font::Font::from_core_graphics_font(
                    requested_font.copy_to_CGFont(),
                ));
            font_id
        }
    }

    fn is_emoji(&self, font_id: FontId) -> bool {
        self.postscript_names_by_font_id
            .get(&font_id)
            .is_some_and(|postscript_name| {
                postscript_name == "AppleColorEmoji" || postscript_name == ".AppleColorEmojiUI"
            })
    }

    fn raster_bounds(&self, params: &RenderGlyphParams) -> Result<Bounds<DevicePixels>> {
        let font = &self.fonts[params.font_id.0];
        let scale = Transform2F::from_scale(params.scale_factor);
        Ok(font
            .raster_bounds(
                params.glyph_id.0,
                params.font_size.into(),
                scale,
                HintingOptions::None,
                font_kit::canvas::RasterizationOptions::GrayscaleAa,
            )?
            .into())
    }

    fn rasterize_glyph(
        &self,
        params: &RenderGlyphParams,
        glyph_bounds: Bounds<DevicePixels>,
    ) -> Result<(Size<DevicePixels>, Vec<u8>)> {
        if glyph_bounds.size.width.0 == 0 || glyph_bounds.size.height.0 == 0 {
            anyhow::bail!("glyph bounds are empty");
        } else {
            // Add an extra pixel when the subpixel variant isn't zero to make room for anti-aliasing.
            let mut bitmap_size = glyph_bounds.size;
            if params.subpixel_variant.x > 0 {
                bitmap_size.width += DevicePixels(1);
            }
            if params.subpixel_variant.y > 0 {
                bitmap_size.height += DevicePixels(1);
            }
            let bitmap_size = bitmap_size;

            let mut bytes;
            let cx;
            if params.is_emoji {
                bytes = vec![0; bitmap_size.width.0 as usize * 4 * bitmap_size.height.0 as usize];
                cx = CGContext::create_bitmap_context(
                    Some(bytes.as_mut_ptr() as *mut _),
                    bitmap_size.width.0 as usize,
                    bitmap_size.height.0 as usize,
                    8,
                    bitmap_size.width.0 as usize * 4,
                    &CGColorSpace::create_device_rgb(),
                    kCGImageAlphaPremultipliedLast,
                );
            } else {
                bytes = vec![0; bitmap_size.width.0 as usize * bitmap_size.height.0 as usize];
                cx = CGContext::create_bitmap_context(
                    Some(bytes.as_mut_ptr() as *mut _),
                    bitmap_size.width.0 as usize,
                    bitmap_size.height.0 as usize,
                    8,
                    bitmap_size.width.0 as usize,
                    &CGColorSpace::create_device_gray(),
                    kCGImageAlphaOnly,
                );
            }

            // Move the origin to bottom left and account for scaling, this
            // makes drawing text consistent with the font-kit's raster_bounds.
            cx.translate(
                -glyph_bounds.origin.x.0 as CGFloat,
                (glyph_bounds.origin.y.0 + glyph_bounds.size.height.0) as CGFloat,
            );
            cx.scale(
                params.scale_factor as CGFloat,
                params.scale_factor as CGFloat,
            );

            let subpixel_shift = params
                .subpixel_variant
                .map(|v| v as f32 / SUBPIXEL_VARIANTS_X as f32);
            cx.set_text_drawing_mode(CGTextDrawingMode::CGTextFill);
            cx.set_gray_fill_color(0.0, 1.0);
            cx.set_allows_antialiasing(true);
            cx.set_should_antialias(true);
            cx.set_allows_font_subpixel_positioning(true);
            cx.set_should_subpixel_position_fonts(true);
            cx.set_allows_font_subpixel_quantization(false);
            cx.set_should_subpixel_quantize_fonts(false);
            self.fonts[params.font_id.0]
                .native_font()
                .clone_with_font_size(f32::from(params.font_size) as CGFloat)
                .draw_glyphs(
                    &[params.glyph_id.0 as CGGlyph],
                    &[CGPoint::new(
                        (subpixel_shift.x / params.scale_factor) as CGFloat,
                        (subpixel_shift.y / params.scale_factor) as CGFloat,
                    )],
                    cx,
                );

            if params.is_emoji {
                // Convert from RGBA with premultiplied alpha to BGRA with straight alpha.
                for pixel in bytes.chunks_exact_mut(4) {
                    swap_rgba_pa_to_bgra(pixel);
                }
            }

            Ok((bitmap_size, bytes))
        }
    }

    fn layout_line(&mut self, text: &str, font_size: Pixels, font_runs: &[FontRun]) -> LineLayout {
        // Construct the attributed string, converting UTF8 ranges to UTF16 ranges.
        let mut string = CFMutableAttributedString::new();
        let mut max_ascent = 0.0f32;
        let mut max_descent = 0.0f32;
        // Index by the attributed UTF-16 string, including synthetic joiners.
        let mut source_offsets = std::mem::take(&mut self.source_offsets_scratch);
        let mut utf16 = std::mem::take(&mut self.utf16_scratch);
        source_offsets.clear();
        utf16.clear();
        source_offsets.reserve(text.len());

        {
            let mut ix_converter = StringIndexConverter::new(&text);
            let mut last_font_run = None;
            for run in font_runs {
                let source_start = ix_converter.utf8_ix;
                let text = &text[source_start..][..run.len];
                // if the fonts are the same, we need to disconnect the text with a ZWNJ
                // to prevent core text from forming ligatures between them
                let needs_zwnj = last_font_run.replace(run.font_id) == Some(run.font_id);

                let utf16_start = string.char_len(); // insert at end of string
                if needs_zwnj {
                    let joiner_start = string.char_len();
                    string.replace_str(
                        &CFString::from_static_string("\u{200C}"),
                        CFRange::init(joiner_start, 0),
                    );
                    source_offsets.extend(std::iter::repeat_n(
                        usize::MAX,
                        (string.char_len() - joiner_start) as usize,
                    ));
                }
                ix_converter.advance_to_utf8_ix(ix_converter.utf8_ix + run.len);

                // Construct from UTF-16 code units rather than an external
                // UTF-8 representation, which can consume a leading BOM.
                utf16.clear();
                for (ix, ch) in text.char_indices() {
                    utf16.extend(ch.encode_utf16(&mut [0; 2]).iter().copied());
                    source_offsets.extend(std::iter::repeat_n(source_start + ix, ch.len_utf16()));
                }
                let native_text = unsafe {
                    CFString::wrap_under_create_rule(CFStringCreateWithCharacters(
                        kCFAllocatorDefault,
                        utf16.as_ptr(),
                        utf16.len() as isize,
                    ))
                };
                string.replace_str(&native_text, CFRange::init(string.char_len(), 0));
                let utf16_end = string.char_len();

                let cf_range = CFRange::init(utf16_start, utf16_end - utf16_start);
                let font = &self.fonts[run.font_id.0];

                let font_metrics = font.metrics();
                let font_scale = font_size.0 / font_metrics.units_per_em as f32;
                max_ascent = max_ascent.max(font_metrics.ascent * font_scale);
                max_descent = max_descent.max(-font_metrics.descent * font_scale);

                unsafe {
                    string.set_attribute(
                        cf_range,
                        kCTFontAttributeName,
                        &font.native_font().clone_with_font_size(font_size.into()),
                    );
                }
            }
        }
        // Retrieve the glyphs from the shaped line, converting UTF16 offsets to UTF8 offsets.
        let line = CTLine::new_with_attributed_string(string.as_concrete_TypeRef());
        let glyph_runs = line.glyph_runs();
        let mut runs = <Vec<ShapedRun>>::with_capacity(glyph_runs.len() as usize);
        for run in glyph_runs.into_iter() {
            let attributes = run.attributes().unwrap();
            let font = unsafe {
                attributes
                    .get(kCTFontAttributeName)
                    .downcast::<CTFont>()
                    .unwrap()
            };
            let font_id = self.id_for_native_font(font);

            let mut glyphs = match runs.last_mut() {
                Some(run) if run.font_id == font_id => &mut run.glyphs,
                _ => {
                    runs.push(ShapedRun {
                        font_id,
                        glyphs: Vec::with_capacity(run.glyph_count().try_into().unwrap_or(0)),
                    });
                    &mut runs.last_mut().unwrap().glyphs
                }
            };
            for ((&glyph_id, position), &glyph_utf16_ix) in run
                .glyphs()
                .iter()
                .zip(run.positions().iter())
                .zip(run.string_indices().iter())
            {
                let glyph_utf16_ix = usize::try_from(glyph_utf16_ix).unwrap();
                let glyph_utf8_ix = source_offsets[glyph_utf16_ix];
                if glyph_utf8_ix == usize::MAX {
                    // Synthetic joiners have no source character.
                    continue;
                }
                // CoreText can return an invisible glyph for U+FEFF. Keep the
                // character in the attributed string for shaping and source
                // indexing, but do not expose it as a drawable glyph.
                if text[glyph_utf8_ix..].starts_with('\u{feff}') {
                    continue;
                }
                glyphs.push(ShapedGlyph {
                    id: GlyphId(glyph_id as u32),
                    position: point(position.x as f32, position.y as f32).map(px),
                    index: glyph_utf8_ix,
                    is_emoji: self.is_emoji(font_id),
                });
            }
            if glyphs.is_empty() {
                runs.pop();
            }
        }
        let typographic_bounds = line.get_typographic_bounds();
        source_offsets.clear();
        utf16.clear();
        self.source_offsets_scratch = source_offsets;
        self.utf16_scratch = utf16;
        LineLayout {
            runs,
            font_size,
            width: typographic_bounds.width.into(),
            ascent: max_ascent.into(),
            descent: max_descent.into(),
            len: text.len(),
        }
    }
}


#[derive(Debug, Clone)]
struct StringIndexConverter<'a> {
    text: &'a str,
    /// Index in UTF-8 bytes
    utf8_ix: usize,
    /// Index in UTF-16 code units
    utf16_ix: usize,
}

impl<'a> StringIndexConverter<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            utf8_ix: 0,
            utf16_ix: 0,
        }
    }

    fn advance_to_utf8_ix(&mut self, utf8_target: usize) {
        for (ix, c) in self.text[self.utf8_ix..].char_indices() {
            if self.utf8_ix + ix >= utf8_target {
                self.utf8_ix += ix;
                return;
            }
            self.utf16_ix += c.len_utf16();
        }
        self.utf8_ix = self.text.len();
    }
}

impl From<Metrics> for FontMetrics {
    fn from(metrics: Metrics) -> Self {
        FontMetrics {
            units_per_em: metrics.units_per_em,
            ascent: metrics.ascent,
            descent: metrics.descent,
            line_gap: metrics.line_gap,
            underline_position: metrics.underline_position,
            underline_thickness: metrics.underline_thickness,
            cap_height: metrics.cap_height,
            x_height: metrics.x_height,
            bounding_box: metrics.bounding_box.into(),
        }
    }
}

impl From<RectF> for Bounds<f32> {
    fn from(rect: RectF) -> Self {
        Bounds {
            origin: point(rect.origin_x(), rect.origin_y()),
            size: size(rect.width(), rect.height()),
        }
    }
}

impl From<RectI> for Bounds<DevicePixels> {
    fn from(rect: RectI) -> Self {
        Bounds {
            origin: point(DevicePixels(rect.origin_x()), DevicePixels(rect.origin_y())),
            size: size(DevicePixels(rect.width()), DevicePixels(rect.height())),
        }
    }
}

impl From<Vector2I> for Size<DevicePixels> {
    fn from(value: Vector2I) -> Self {
        size(value.x().into(), value.y().into())
    }
}

impl From<RectI> for Bounds<i32> {
    fn from(rect: RectI) -> Self {
        Bounds {
            origin: point(rect.origin_x(), rect.origin_y()),
            size: size(rect.width(), rect.height()),
        }
    }
}

impl From<Point<u32>> for Vector2I {
    fn from(size: Point<u32>) -> Self {
        Vector2I::new(size.x as i32, size.y as i32)
    }
}

impl From<Vector2F> for Size<f32> {
    fn from(vec: Vector2F) -> Self {
        size(vec.x(), vec.y())
    }
}

impl From<FontWeight> for FontkitWeight {
    fn from(value: FontWeight) -> Self {
        FontkitWeight(value.0)
    }
}

impl From<FontStyle> for FontkitStyle {
    fn from(style: FontStyle) -> Self {
        match style {
            FontStyle::Normal => FontkitStyle::Normal,
            FontStyle::Italic => FontkitStyle::Italic,
            FontStyle::Oblique => FontkitStyle::Oblique,
        }
    }
}

// Some fonts may have no attributes despite `core_text` requiring them (and panicking).
// This is the same version as `core_text` has without `expect` calls.
mod lenient_font_attributes {
    use core_foundation::{
        base::{CFRetain, CFType, TCFType},
        string::{CFString, CFStringRef},
    };
    use core_text::font_descriptor::{
        CTFontDescriptor, CTFontDescriptorCopyAttribute, kCTFontFamilyNameAttribute,
    };

    pub fn family_name(descriptor: &CTFontDescriptor) -> Option<String> {
        unsafe { get_string_attribute(descriptor, kCTFontFamilyNameAttribute) }
    }

    fn get_string_attribute(
        descriptor: &CTFontDescriptor,
        attribute: CFStringRef,
    ) -> Option<String> {
        unsafe {
            let value = CTFontDescriptorCopyAttribute(descriptor.as_concrete_TypeRef(), attribute);
            if value.is_null() {
                return None;
            }

            let value = CFType::wrap_under_create_rule(value);
            assert!(value.instance_of::<CFString>());
            let s = wrap_under_get_rule(value.as_CFTypeRef() as CFStringRef);
            Some(s.to_string())
        }
    }

    unsafe fn wrap_under_get_rule(reference: CFStringRef) -> CFString {
        unsafe {
            assert!(!reference.is_null(), "Attempted to create a NULL object.");
            let reference = CFRetain(reference as *const ::std::os::raw::c_void) as CFStringRef;
            TCFType::wrap_under_create_rule(reference)
        }
    }
}

#[cfg(test)]
mod tests {

    use std::sync::Arc;

    use core_foundation::{
        array::{CFArray, CFArrayRef},
        attributed_string::CFMutableAttributedString,
        base::{CFRange, CFType, TCFType},
        dictionary::CFDictionary,
        number::CFNumber,
        string::{CFString, CFStringRef},
    };
    use core_graphics::{
        font::CGGlyph,
        geometry::{CGAffineTransform, CGSize},
    };
    use core_text::{
        font::{CTFont, CTFontRef},
        font_descriptor::{
            CTFontDescriptorRef, SymbolicTraitAccessors, kCTFontCascadeListAttribute,
            kCTFontFeatureSettingsAttribute, kCTFontHorizontalOrientation, new_from_attributes,
        },
        line::CTLine,
        string_attributes::kCTFontAttributeName,
    };
    use objc2_app_kit::{
        NSFont, NSFontDescriptorSymbolicTraits, NSFontDescriptorSystemDesignSerif,
        NSFontWeightRegular,
    };

    use super::{native_system_mono_font, native_system_serif_font};
    use crate::{
        FontFeatures, FontRun, FontStyle, FontWeight, GlyphId, MacTextSystem, PlatformTextSystem,
        TextSystem, font, px,
    };

    #[link(name = "CoreText", kind = "framework")]
    unsafe extern "C" {
        static kCTFontOpenTypeFeatureTag: CFStringRef;
        static kCTFontOpenTypeFeatureValue: CFStringRef;
        static kCTFontFeatureTypeSelectorsKey: CFStringRef;

        fn CTFontCopyFeatures(font: CTFontRef) -> CFArrayRef;
        fn CTFontCopyFeatureSettings(font: CTFontRef) -> CFArrayRef;
        fn CTFontCreateCopyWithAttributes(
            font: CTFontRef,
            size: f64,
            matrix: *const CGAffineTransform,
            attributes: CTFontDescriptorRef,
        ) -> CTFontRef;
    }

    // An independent native copy, deliberately avoiding the GPUI feature
    // builder. Typed owners survive every CoreFoundation retain operation.
    fn native_feature_copy(reference: &CTFont, features: &FontFeatures) -> CTFont {
        let tag_key = unsafe { CFString::wrap_under_get_rule(kCTFontOpenTypeFeatureTag) };
        let value_key = unsafe { CFString::wrap_under_get_rule(kCTFontOpenTypeFeatureValue) };
        let settings: Vec<_> = features
            .tag_value_list()
            .iter()
            .map(|(tag, value)| {
                CFDictionary::from_CFType_pairs(&[
                    (tag_key.clone(), CFString::new(tag).as_CFType()),
                    (value_key.clone(), CFNumber::from(*value as i32).as_CFType()),
                ])
            })
            .collect();
        let settings = CFArray::from_CFTypes(&settings);
        let attributes = CFDictionary::from_CFType_pairs(&[(
            unsafe { CFString::wrap_under_get_rule(kCTFontFeatureSettingsAttribute) },
            settings.as_CFType(),
        )]);
        let descriptor = new_from_attributes(&attributes);
        unsafe {
            CTFont::wrap_under_create_rule(CTFontCreateCopyWithAttributes(
                reference.as_concrete_TypeRef(),
                0.0,
                std::ptr::null(),
                descriptor.as_concrete_TypeRef(),
            ))
        }
    }

    fn normalized_feature_settings(font: &CTFont) -> Option<CFType> {
        let settings = unsafe { CTFontCopyFeatureSettings(font.as_concrete_TypeRef()) };
        (!settings.is_null()).then(|| unsafe { CFType::wrap_under_create_rule(settings.cast()) })
    }

    fn native_advertises_feature(font: &CTFont, tag: &str, value: i64) -> bool {
        let features = unsafe { CTFontCopyFeatures(font.as_concrete_TypeRef()) };
        if features.is_null() {
            return false;
        }
        let features: CFArray<CFType> = unsafe { CFArray::wrap_under_create_rule(features) };
        let selectors_key =
            unsafe { CFString::wrap_under_get_rule(kCTFontFeatureTypeSelectorsKey) };
        let tag_key = unsafe { CFString::wrap_under_get_rule(kCTFontOpenTypeFeatureTag) };
        let value_key = unsafe { CFString::wrap_under_get_rule(kCTFontOpenTypeFeatureValue) };
        features.iter().any(|feature| {
            let Some(dictionary) = feature.downcast::<CFDictionary>() else {
                return false;
            };
            let dictionary: CFDictionary<CFString, CFType> =
                unsafe { CFDictionary::wrap_under_get_rule(dictionary.as_concrete_TypeRef()) };
            let Some(selectors) = dictionary
                .find(&selectors_key)
                .and_then(|selectors| selectors.downcast::<CFArray>())
            else {
                return false;
            };
            let selectors: CFArray<CFType> =
                unsafe { CFArray::wrap_under_get_rule(selectors.as_concrete_TypeRef()) };
            selectors.iter().any(|selector| {
                let Some(dictionary) = selector.downcast::<CFDictionary>() else {
                    return false;
                };
                let dictionary: CFDictionary<CFString, CFType> =
                    unsafe { CFDictionary::wrap_under_get_rule(dictionary.as_concrete_TypeRef()) };
                dictionary
                    .find(&tag_key)
                    .and_then(|tag| tag.downcast::<CFString>())
                    .is_some_and(|actual| actual == tag)
                    && dictionary
                        .find(&value_key)
                        .and_then(|value| value.downcast::<CFNumber>())
                        .and_then(|value| value.to_i64())
                        == Some(value)
            })
        })
    }

    fn native_shaped_glyphs(font: &CTFont, text: &str) -> Vec<CGGlyph> {
        native_shaped_line(font, text)
            .glyph_runs()
            .iter()
            .flat_map(|run| run.glyphs().into_owned())
            .collect()
    }

    fn native_shaped_line(font: &CTFont, text: &str) -> CTLine {
        let mut string = CFMutableAttributedString::new();
        string.replace_str(&CFString::new(text), CFRange::init(0, 0));
        unsafe {
            string.set_attribute(
                CFRange::init(0, string.char_len()),
                kCTFontAttributeName,
                font,
            );
        }
        CTLine::new_with_attributed_string(string.as_concrete_TypeRef())
    }

    // Independent Source-equivalent AppKit creation at each actual point size.
    // This does not call the implementation's fixed-size factory or resolve a
    // font by family/PS name; the Swift oracle supplies a separate API caller.
    fn reference_native_serif(point_size: f64, italic: bool) -> CTFont {
        let reference = NSFont::systemFontOfSize_weight(point_size, unsafe { NSFontWeightRegular });
        let design = reference
            .fontDescriptor()
            .fontDescriptorWithDesign(unsafe { NSFontDescriptorSystemDesignSerif })
            .expect("independent AppKit serif design");
        let descriptor = if italic {
            design.fontDescriptorWithSymbolicTraits(
                design.symbolicTraits() | NSFontDescriptorSymbolicTraits::TraitItalic,
            )
        } else {
            design
        };
        let reference = NSFont::fontWithDescriptor_size(&descriptor, point_size)
            .expect("independent AppKit serif face");
        unsafe { CTFont::wrap_under_get_rule((&*reference as *const NSFont).cast()) }
    }

    #[test]
    fn test_ouros_system_serif_preserves_appkit_identity_style_metrics_and_cache() {
        objc::rc::autoreleasepool(|| {
            let fonts = MacTextSystem::new();
            let mut selected = Vec::new();
            for italic in [false, true] {
                let reference = reference_native_serif(52.0, italic);
                assert_eq!(
                    native_system_serif_font(italic).unwrap().native_font(),
                    reference
                );
                let mut requested = font(".OurosSystemSerif");
                requested.style = if italic {
                    FontStyle::Italic
                } else {
                    FontStyle::Normal
                };
                let id = fonts.font_id(&requested).unwrap();
                assert_eq!(fonts.font_id(&requested).unwrap(), id);
                selected.push(id);
                let state = fonts.0.read();
                let native = state.fonts[id.0].native_font();
                assert_eq!(native.postscript_name(), reference.postscript_name());
                assert_eq!(native.family_name(), reference.family_name());
                assert_eq!(native.pt_size(), 52.0);
                assert_eq!(native.symbolic_traits().is_italic(), italic);
                assert_eq!(native.symbolic_traits(), reference.symbolic_traits());
                assert_native_descriptor_preserved(&native, &reference);
                for (actual, expected) in [
                    (native.ascent(), reference.ascent()),
                    (native.descent(), reference.descent()),
                    (native.leading(), reference.leading()),
                ] {
                    assert!(actual.is_finite());
                    assert!((actual - expected).abs() < 1e-6);
                }
            }
            assert_ne!(
                selected[0], selected[1],
                "real italic must have its own native face"
            );
            assert_eq!(fonts.0.read().fonts.len(), 2);
        });
    }

    #[test]
    fn test_ouros_system_serif_source_sizes_match_native_shaping() {
        objc::rc::autoreleasepool(|| {
            let fonts = MacTextSystem::new();
            let text = "Music 0123456789 ffi";
            for italic in [false, true] {
                let mut requested = font(".OurosSystemSerif");
                requested.style = if italic {
                    FontStyle::Italic
                } else {
                    FontStyle::Normal
                };
                let id = fonts.font_id(&requested).unwrap();
                for point_size in [16.0, 34.0, 52.0] {
                    let reference = reference_native_serif(point_size, italic);
                    let actual = fonts.0.read().fonts[id.0]
                        .native_font()
                        .clone_with_font_size(point_size);
                    assert_eq!(actual.postscript_name(), reference.postscript_name());
                    assert_eq!(actual.symbolic_traits(), reference.symbolic_traits());
                    for (actual, expected) in [
                        (actual.ascent(), reference.ascent()),
                        (actual.descent(), reference.descent()),
                        (actual.leading(), reference.leading()),
                    ] {
                        assert!(actual.is_finite());
                        assert!((actual - expected).abs() < 1e-6);
                    }
                    let expected = native_shaped_line(&reference, text);
                    let expected_glyphs: Vec<_> = expected
                        .glyph_runs()
                        .iter()
                        .flat_map(|run| run.glyphs().into_owned())
                        .collect();
                    let expected_positions: Vec<_> = expected
                        .glyph_runs()
                        .iter()
                        .flat_map(|run| run.positions().into_owned())
                        .collect();
                    let actual = fonts.layout_line(
                        text,
                        px(point_size as f32),
                        &[FontRun {
                            font_id: id,
                            len: text.len(),
                        }],
                    );
                    let actual_glyphs: Vec<_> = actual
                        .runs
                        .iter()
                        .flat_map(|run| run.glyphs.iter().map(|glyph| glyph.id.0 as CGGlyph))
                        .collect();
                    let actual_positions: Vec<_> = actual
                        .runs
                        .iter()
                        .flat_map(|run| run.glyphs.iter().map(|glyph| glyph.position))
                        .collect();
                    assert_eq!(actual_glyphs, expected_glyphs);
                    assert_eq!(actual_positions.len(), expected_positions.len());
                    for (actual, expected) in actual_positions.into_iter().zip(expected_positions) {
                        assert!((f64::from(f32::from(actual.x)) - expected.x).abs() < 1e-4);
                        assert!((f64::from(f32::from(actual.y)) - expected.y).abs() < 1e-4);
                    }
                    assert!(
                        (f64::from(f32::from(actual.width))
                            - expected.get_typographic_bounds().width)
                            .abs()
                            < 1e-4
                    );
                }
            }
        });
    }

    #[test]
    fn test_ouros_system_serif_refuses_unimplemented_weights_and_synthetic_oblique() {
        let fonts = MacTextSystem::new();
        for (style, weight) in [
            (FontStyle::Oblique, FontWeight::NORMAL),
            (FontStyle::Italic, FontWeight::BOLD),
            (FontStyle::Normal, FontWeight::LIGHT),
        ] {
            let mut requested = font(".OurosSystemSerif");
            requested.style = style;
            requested.weight = weight;
            assert!(fonts.font_id(&requested).is_err());
        }
        assert!(fonts.0.read().fonts.is_empty());
    }

    #[test]
    fn test_ouros_system_serif_offscreen_shaping_is_native_bounded_and_has_no_font_fallback() {
        objc::rc::autoreleasepool(|| {
            let fonts = TextSystem::new(Arc::new(MacTextSystem::new()));
            let text = "Music 0123456789 ffi";
            for italic in [false, true] {
                let mut requested = font(".OurosSystemSerif");
                requested.style = if italic {
                    FontStyle::Italic
                } else {
                    FontStyle::Normal
                };
                for point_size in [16.0, 34.0, 52.0] {
                    let actual = fonts
                        .shape_line_for_font(text, px(point_size as f32), &requested)
                        .unwrap();
                    let expected =
                        native_shaped_line(&reference_native_serif(point_size, italic), text);
                    let expected_glyphs: Vec<_> = expected
                        .glyph_runs()
                        .iter()
                        .flat_map(|run| run.glyphs().into_owned())
                        .collect();
                    let actual_glyphs: Vec<_> = actual
                        .runs
                        .iter()
                        .flat_map(|run| run.glyphs.iter().map(|glyph| glyph.id.0 as CGGlyph))
                        .collect();
                    assert_eq!(actual_glyphs, expected_glyphs);
                    assert!(
                        (f64::from(f32::from(actual.width))
                            - expected.get_typographic_bounds().width)
                            .abs()
                            < 1e-4
                    );
                    assert!(
                        actual
                            .runs
                            .iter()
                            .all(|run| fonts.get_font_for_id(run.font_id).as_ref()
                                == Some(&requested))
                    );
                }
            }
            let requested = font(".OurosSystemSerif");
            for size in [f32::NAN, f32::INFINITY, -1.0, 0.0, 1025.0] {
                assert!(
                    fonts
                        .shape_line_for_font(text, px(size), &requested)
                        .is_err()
                );
            }
            for text in [
                "one\ntwo".to_owned(),
                "one\rtwo".to_owned(),
                "x".repeat(16 * 1024 + 1),
            ] {
                assert!(
                    fonts
                        .shape_line_for_font(&text, px(16.0), &requested)
                        .is_err()
                );
            }
            assert!(
                fonts
                    .shape_line_for_font(text, px(16.0), &font(".OurosMissingSerifFixture"))
                    .is_err()
            );
            let mut synthetic = requested;
            synthetic.style = FontStyle::Oblique;
            assert!(
                fonts
                    .shape_line_for_font(text, px(16.0), &synthetic)
                    .is_err()
            );
        });
    }

    fn measured_mono_advances(font: &CTFont) -> [CGSize; 3] {
        let characters = [u16::from(b'm'), u16::from(b'i'), u16::from(b'W')];
        let mut glyphs = [0; 3];
        // The initialized arrays have exactly the count supplied to CoreText.
        assert!(unsafe {
            font.get_glyphs_for_characters(characters.as_ptr(), glyphs.as_mut_ptr(), 3)
        });
        assert!(glyphs.iter().all(|glyph| *glyph != 0));
        let mut advances = [CGSize::new(0.0, 0.0); 3];
        let total = unsafe {
            font.get_advances_for_glyphs(
                kCTFontHorizontalOrientation,
                glyphs.as_ptr(),
                advances.as_mut_ptr(),
                3,
            )
        };
        assert!(total.is_finite() && total > 0.0);
        assert!(advances.iter().all(|advance| {
            advance.width.is_finite() && advance.width > 0.0 && advance.height.is_finite()
        }));
        advances
    }

    fn assert_native_descriptor_preserved(actual: &CTFont, reference: &CTFont) {
        let attributes = actual.copy_descriptor().attributes();
        let reference_attributes = reference.copy_descriptor().attributes();
        let feature_key = unsafe { CFString::wrap_under_get_rule(kCTFontFeatureSettingsAttribute) };
        let cascade_key = unsafe { CFString::wrap_under_get_rule(kCTFontCascadeListAttribute) };
        let (keys, values) = reference_attributes.get_keys_and_values();
        for (key, value) in keys.into_iter().zip(values) {
            // These pointers belong to the live typed reference dictionary.
            let key = unsafe { CFString::wrap_under_get_rule(key.cast()) };
            if key == feature_key || key == cascade_key {
                continue;
            }
            let value = unsafe { CFType::wrap_under_get_rule(value) };
            let actual = attributes
                .find(&key)
                .expect("native descriptor attribute lost");
            assert_eq!(&*actual, &value, "native descriptor attribute {key:?}");
        }
    }

    #[test]
    fn test_ouros_system_mono_preserves_appkit_identity_metrics_and_cache() {
        objc::rc::autoreleasepool(|| {
            // This independent AppKit call is the Source reference, rather
            // than a family-name query or another arbitrary monospaced face.
            let reference =
                NSFont::monospacedSystemFontOfSize_weight(14.0, unsafe { NSFontWeightRegular });
            let reference_native =
                unsafe { CTFont::wrap_under_get_rule((&*reference as *const NSFont).cast()) };
            assert_eq!(native_system_mono_font().native_font(), reference_native);
            let reference_advances = measured_mono_advances(&reference_native);

            let fonts = MacTextSystem::new();
            let mut ids = Vec::new();
            for features in [FontFeatures::default(), FontFeatures::disable_ligatures()] {
                let expected = native_feature_copy(&reference_native, &features);
                let mut requested = font(".OurosSystemMono");
                requested.features = features;
                let id = fonts.font_id(&requested).unwrap();
                assert_eq!(fonts.font_id(&requested).unwrap(), id);
                ids.push(id);

                let state = fonts.0.read();
                let loaded = &state.fonts[id.0];
                let native = loaded.native_font();
                assert!(loaded.is_monospace());
                assert_eq!(native.postscript_name(), reference.fontName().to_string());
                assert_eq!(
                    native.family_name(),
                    reference.familyName().unwrap().to_string()
                );
                assert_eq!(native.pt_size(), reference.pointSize());
                assert_eq!(native.symbolic_traits(), reference_native.symbolic_traits());
                assert_eq!(
                    native.all_traits().as_CFType(),
                    reference_native.all_traits().as_CFType()
                );
                assert_native_descriptor_preserved(&native, &reference_native);
                // CoreText normalizes unsupported/default settings to NULL.
                // Match its independent result rather than requiring calt
                // support that the Source system face does not advertise.
                assert_eq!(
                    normalized_feature_settings(&native),
                    normalized_feature_settings(&expected),
                );
                assert_eq!(
                    native_shaped_glyphs(&native, "0"),
                    native_shaped_glyphs(&expected, "0")
                );
                for (actual, expected) in [
                    (native.ascent(), reference.ascender()),
                    (native.descent(), -reference.descender()),
                    (native.leading(), reference.leading()),
                ] {
                    assert!((actual - expected).abs() < 1e-6);
                }
                for (actual, expected) in measured_mono_advances(&native)
                    .iter()
                    .zip(reference_advances)
                {
                    assert!((actual.width - expected.width).abs() < 1e-6);
                    assert!((actual.height - expected.height).abs() < 1e-6);
                }
            }
            // Features retain their own native font, and repeated selection
            // adds no extra cache entries.
            assert_ne!(ids[0], ids[1]);
            assert_eq!(fonts.0.read().fonts.len(), 2);
        });
    }

    #[test]
    fn test_ouros_system_mono_supported_feature_matches_native_shaping() {
        objc::rc::autoreleasepool(|| {
            let reference =
                NSFont::monospacedSystemFontOfSize_weight(14.0, unsafe { NSFontWeightRegular });
            let reference =
                unsafe { CTFont::wrap_under_get_rule((&*reference as *const NSFont).cast()) };
            assert!(native_advertises_feature(&reference, "ss03", 1));
            let features = FontFeatures(Arc::new(vec![("ss03".into(), 1)]));
            let expected = native_feature_copy(&reference, &features);
            let expected_settings = normalized_feature_settings(&expected);
            assert!(expected_settings.is_some());
            let original_glyphs = native_shaped_glyphs(&reference, "0");
            let expected_glyphs = native_shaped_glyphs(&expected, "0");
            assert_eq!(expected_glyphs.len(), 1);
            assert_ne!(original_glyphs, expected_glyphs);

            let fonts = MacTextSystem::new();
            let mut requested = font(".OurosSystemMono");
            requested.features = features;
            let id = fonts.font_id(&requested).unwrap();
            assert_eq!(fonts.font_id(&requested).unwrap(), id);
            {
                let state = fonts.0.read();
                let actual = state.fonts[id.0].native_font();
                assert_eq!(normalized_feature_settings(&actual), expected_settings);
                assert_eq!(actual.postscript_name(), reference.postscript_name());
                assert_eq!(actual.pt_size(), reference.pt_size());
                assert_native_descriptor_preserved(&actual, &reference);
                assert_eq!(native_shaped_glyphs(&actual, "0"), expected_glyphs);
            }
            let layout = fonts.layout_line(
                "0",
                px(14.0),
                &[FontRun {
                    font_id: id,
                    len: 1,
                }],
            );
            let actual_glyphs: Vec<_> = layout
                .runs
                .iter()
                .flat_map(|run| run.glyphs.iter().map(|glyph| glyph.id.0 as CGGlyph))
                .collect();
            assert_eq!(actual_glyphs, expected_glyphs);
        });
    }

    #[test]
    fn native_shaping_keeps_emoji_source_and_positioned_glyphs() {
        let fonts = MacTextSystem::new();
        let font_id = fonts.font_id(&font("Helvetica")).unwrap();
        let text = "A😀a\u{301}ב";
        let native_font = fonts.0.read().fonts[font_id.0]
            .native_font()
            .clone_with_font_size(24.0);
        let native = native_shaped_line(&native_font, text);
        let expected: Vec<_> = native.glyph_runs().iter()
            .flat_map(|run| {
                run.glyphs().iter().copied()
                    .zip(run.positions().iter().copied())
                    .collect::<Vec<_>>()
            })
            .collect();
        let actual = fonts.layout_line(text, px(24.), &[FontRun { font_id, len: text.len() }]);
        let glyphs: Vec<_> = actual.runs.iter().flat_map(|run| &run.glyphs).collect();
        assert_eq!(glyphs.len(), expected.len());
        for (glyph, (native_id, native_position)) in glyphs.iter().zip(expected) {
            assert_eq!(glyph.id.0, native_id as u32);
            assert!((f64::from(f32::from(glyph.position.x)) - native_position.x).abs() < 1e-4);
            assert!((f64::from(f32::from(glyph.position.y)) - native_position.y).abs() < 1e-4);
            assert!(text.is_char_boundary(glyph.index));
        }
        assert!(glyphs.iter().any(|glyph| glyph.index == text.find('😀').unwrap()));
    }

    #[test]
    fn layout_line_preserves_bidi_source_offsets() {
        let fonts = MacTextSystem::new();
        let font_id = fonts.font_id(&font("Helvetica")).unwrap();
        let text = "a אבג z";
        let layout = fonts.layout_line(text, px(16.), &[FontRun { font_id, len: text.len() }]);
        let indices: Vec<_> = layout.runs.iter()
            .flat_map(|run| run.glyphs.iter().map(|glyph| glyph.index))
            .collect();
        assert!(indices.iter().all(|&ix| ix < text.len() && text.is_char_boundary(ix)));
        assert!(indices.windows(2).any(|pair| pair[0] > pair[1]));
    }

    #[test]
    fn test_layout_line_bom_char() {
        let fonts = MacTextSystem::new();
        let font_id = fonts.font_id(&font("Helvetica")).unwrap();
        let line = "\u{feff}";
        let mut style = FontRun {
            font_id,
            len: line.len(),
        };

        let layout = fonts.layout_line(line, px(16.), &[style]);
        assert_eq!(layout.len, line.len());
        assert!(layout.runs.is_empty());

        let line = "a\u{feff}b";
        style.len = line.len();
        let layout = fonts.layout_line(line, px(16.), &[style]);
        assert_eq!(layout.len, line.len());
        assert_eq!(layout.runs.len(), 1);
        assert_eq!(layout.runs[0].glyphs.len(), 2);
        assert_eq!(layout.runs[0].glyphs[0].id, GlyphId(68u32)); // a
        // There's no glyph for \u{feff}
        assert_eq!(layout.runs[0].glyphs[1].id, GlyphId(69u32)); // b
        assert_eq!(layout.runs[0].glyphs[0].index, 0);
        assert_eq!(layout.runs[0].glyphs[1].index, "a\u{feff}".len());

        let line = "\u{feff}ab";
        let font_runs = &[
            FontRun {
                len: "\u{feff}".len(),
                font_id,
            },
            FontRun {
                len: "ab".len(),
                font_id,
            },
        ];
        let layout = fonts.layout_line(line, px(16.), font_runs);
        assert_eq!(layout.len, line.len());
        assert_eq!(layout.runs.len(), 1);
        assert_eq!(layout.runs[0].glyphs.len(), 2);
        // There's no glyph for \u{feff}
        assert_eq!(layout.runs[0].glyphs[0].id, GlyphId(68u32)); // a
        assert_eq!(layout.runs[0].glyphs[1].id, GlyphId(69u32)); // b
        assert_eq!(layout.runs[0].glyphs[0].index, "\u{feff}".len());
        assert_eq!(layout.runs[0].glyphs[1].index, "\u{feff}a".len());
    }

    #[test]
    fn bom_with_repeated_scalars_and_emoji_preserves_source_offsets() {
        let fonts = MacTextSystem::new();
        let font_id = fonts.font_id(&font("Helvetica")).unwrap();
        let text = "\u{feff}aa😀a\u{feff}😀a";
        let split_runs = [
            FontRun { font_id, len: "\u{feff}aa".len() },
            FontRun { font_id, len: "😀a\u{feff}".len() },
            FontRun { font_id, len: "😀a".len() },
        ];
        let single_run = [FontRun { font_id, len: text.len() }];
        for runs in [&single_run[..], &split_runs[..]] {
            let layout = fonts.layout_line(text, px(16.), runs);
            assert!(layout.runs.iter().all(|run| !run.glyphs.is_empty()));
            let indices: Vec<_> = layout.runs.iter()
                .flat_map(|run| run.glyphs.iter().map(|glyph| glyph.index))
                .collect();
            for (index, ch) in text.char_indices() {
                if ch == '\u{feff}' {
                    assert!(!indices.contains(&index));
                } else {
                    assert!(indices.contains(&index), "missing {ch:?} at byte {index}");
                }
            }
        }
    }

    #[test]
    fn shaping_reuses_cleared_source_and_utf16_scratch() {
        let fonts = MacTextSystem::new();
        let font_id = fonts.font_id(&font("Helvetica")).unwrap();
        let first = "aa😀";
        let layout = fonts.layout_line(first, px(16.), &[FontRun { font_id, len: first.len() }]);
        assert!(layout.runs.iter().flat_map(|run| &run.glyphs).any(|glyph| glyph.index == 2));
        let (source_capacity, utf16_capacity) = {
            let state = fonts.0.read();
            assert!(state.source_offsets_scratch.is_empty());
            assert!(state.utf16_scratch.is_empty());
            (state.source_offsets_scratch.capacity(), state.utf16_scratch.capacity())
        };
        let layout = fonts.layout_line("b", px(16.), &[FontRun { font_id, len: 1 }]);
        assert!(!layout.runs.is_empty());
        assert!(layout.runs.iter().flat_map(|run| &run.glyphs).all(|glyph| glyph.index == 0));
        let state = fonts.0.read();
        assert!(state.source_offsets_scratch.is_empty());
        assert!(state.utf16_scratch.is_empty());
        assert_eq!(state.source_offsets_scratch.capacity(), source_capacity);
        assert_eq!(state.utf16_scratch.capacity(), utf16_capacity);
    }

    #[test]
    fn combining_text_and_inserted_joiners_keep_source_indices() {
        let fonts = MacTextSystem::new();
        let font_id = fonts.font_id(&font("Helvetica")).unwrap();
        let text = "\u{feff}e\u{301}xyz";
        let runs = [
            FontRun { font_id, len: "\u{feff}".len() },
            FontRun { font_id, len: "e\u{301}".len() },
            FontRun { font_id, len: "xyz".len() },
        ];
        let layout = fonts.layout_line(text, px(16.), &runs);
        let indices: Vec<_> = layout.runs.iter()
            .flat_map(|run| run.glyphs.iter().map(|glyph| glyph.index))
            .collect();
        assert!(indices.contains(&"\u{feff}".len()));
        for ch in ['x', 'y', 'z'] {
            assert!(indices.contains(&text.find(ch).unwrap()));
        }
        assert!(indices.iter().all(|&ix| ix < text.len() && text.is_char_boundary(ix)));
    }

    #[test]
    fn test_layout_line_zwnj_insertion() {
        let fonts = MacTextSystem::new();
        let font_id = fonts.font_id(&font("Helvetica")).unwrap();

        let text = "hello world";
        let font_runs = &[
            FontRun { font_id, len: 5 }, // "hello"
            FontRun { font_id, len: 6 }, // " world"
        ];

        let layout = fonts.layout_line(text, px(16.), font_runs);
        assert_eq!(layout.len, text.len());

        for run in &layout.runs {
            for glyph in &run.glyphs {
                assert!(
                    glyph.index < text.len(),
                    "Glyph index {} is out of bounds for text length {}",
                    glyph.index,
                    text.len()
                );
            }
        }

        // Test with different font runs - should not insert ZWNJ
        let font_id2 = fonts.font_id(&font("Times")).unwrap_or(font_id);
        let font_runs_different = &[
            FontRun { font_id, len: 5 }, // "hello"
            // " world"
            FontRun {
                font_id: font_id2,
                len: 6,
            },
        ];

        let layout2 = fonts.layout_line(text, px(16.), font_runs_different);
        assert_eq!(layout2.len, text.len());

        for run in &layout2.runs {
            for glyph in &run.glyphs {
                assert!(
                    glyph.index < text.len(),
                    "Glyph index {} is out of bounds for text length {}",
                    glyph.index,
                    text.len()
                );
            }
        }
    }

    #[test]
    fn test_layout_line_zwnj_edge_cases() {
        let fonts = MacTextSystem::new();
        let font_id = fonts.font_id(&font("Helvetica")).unwrap();

        let text = "hello";
        let font_runs = &[FontRun { font_id, len: 5 }];
        let layout = fonts.layout_line(text, px(16.), font_runs);
        assert_eq!(layout.len, text.len());

        let text = "abc";
        let font_runs = &[
            FontRun { font_id, len: 1 }, // "a"
            FontRun { font_id, len: 1 }, // "b"
            FontRun { font_id, len: 1 }, // "c"
        ];
        let layout = fonts.layout_line(text, px(16.), font_runs);
        assert_eq!(layout.len, text.len());

        for run in &layout.runs {
            for glyph in &run.glyphs {
                assert!(
                    glyph.index < text.len(),
                    "Glyph index {} is out of bounds for text length {}",
                    glyph.index,
                    text.len()
                );
            }
        }

        // Test with empty text
        let text = "";
        let font_runs = &[];
        let layout = fonts.layout_line(text, px(16.), font_runs);
        assert_eq!(layout.len, 0);
        assert!(layout.runs.is_empty());
    }
}
