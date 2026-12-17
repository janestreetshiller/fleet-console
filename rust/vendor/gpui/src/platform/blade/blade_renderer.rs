// Doing `if let` gives you nice scoping with passes/encoders
#![allow(irrefutable_let_patterns)]

use super::{BladeAtlas, BladeContext};
use crate::{
    Background, Bounds, DevicePixels, GpuSpecs, MonochromeSprite, Path, Point, PolychromeSprite,
    PrimitiveBatch, Quad, ScaledPixels, Scene, Shadow, Size, Underline,
};
use anyhow::Context as _;
use blade_graphics as gpu;
use blade_util::{BufferBelt, BufferBeltDescriptor};
use bytemuck::{Pod, Zeroable};
#[cfg(target_os = "macos")]
use media::core_video::CVMetalTextureCache;
use std::sync::Arc;

const MAX_FRAME_TIME_MS: u32 = 10000;

/// Path passes are optional. Plain text and sprite frames require no path images.
#[derive(Clone, Copy)]
struct PathTargets {
    texture: gpu::Texture,
    view: gpu::TextureView,
    msaa_texture: Option<gpu::Texture>,
    msaa_view: Option<gpu::TextureView>,
    extent: gpu::Extent,
}

impl PathTargets {
    fn new(gpu: &gpu::Context, format: gpu::TextureFormat, size: gpu::Extent, samples: u32) -> anyhow::Result<Self> {
        let (texture, view, extent, samples) = match create_path_intermediate_texture(gpu, format, size.width, size.height) {
            Ok((texture, view)) => (texture, view, size, samples),
            Err(gpu::GraphicsError::OutOfDeviceMemory(_)) => {
                let reduced = half_extent(size);
                let (texture, view) = create_path_intermediate_texture(gpu, format, reduced.width, reduced.height)?;
                log::warn!("GPU memory pressure: reduced path raster target to {reduced:?}");
                (texture, view, reduced, 1)
            }
            Err(error) => return Err(error.into()),
        };
        let msaa = match create_msaa_texture_if_needed(gpu, format, extent.width, extent.height, samples) {
            Ok(msaa) => msaa,
            Err(gpu::GraphicsError::OutOfDeviceMemory(_)) => {
                log::warn!("GPU memory pressure: disabling path MSAA for this drawable");
                None
            }
            Err(error) => {
                gpu.destroy_texture_view(view);
                gpu.destroy_texture(texture);
                return Err(anyhow::Error::new(error).context(format!(
                    "allocate path MSAA {}x{}, samples={samples}, format={format:?}",
                    size.width, size.height,
                )));
            }
        };
        let (msaa_texture, msaa_view) = msaa.unzip();
        Ok(Self { texture, view, msaa_texture, msaa_view, extent })
    }

    fn destroy(self, gpu: &gpu::Context) {
        if let Some(view) = self.msaa_view {
            gpu.destroy_texture_view(view);
        }
        if let Some(texture) = self.msaa_texture {
            gpu.destroy_texture(texture);
        }
        gpu.destroy_texture_view(self.view);
        gpu.destroy_texture(self.texture);
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct GlobalParams {
    viewport_size: [f32; 2],
    pixel_scale: [f32; 2],
    premultiplied_alpha: u32,
    pad: u32,
}

//Note: we can't use `Bounds` directly here because
// it doesn't implement Pod + Zeroable
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct PodBounds {
    origin: [f32; 2],
    size: [f32; 2],
}

impl From<Bounds<ScaledPixels>> for PodBounds {
    fn from(bounds: Bounds<ScaledPixels>) -> Self {
        Self {
            origin: [bounds.origin.x.0, bounds.origin.y.0],
            size: [bounds.size.width.0, bounds.size.height.0],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct SurfaceParams {
    bounds: PodBounds,
    content_mask: PodBounds,
    contour_clip: u32,
    contour_pad: u32,
}

#[derive(blade_macros::ShaderData)]
struct ShaderQuadsData {
    globals: GlobalParams,
    b_quads: gpu::BufferPiece,
    b_contour_masks: gpu::BufferPiece,
}

#[derive(blade_macros::ShaderData)]
struct ShaderShadowsData {
    globals: GlobalParams,
    b_shadows: gpu::BufferPiece,
    b_contour_masks: gpu::BufferPiece,
}

#[derive(blade_macros::ShaderData)]
struct ShaderPathRasterizationData {
    globals: GlobalParams,
    b_path_vertices: gpu::BufferPiece,
    b_contour_masks: gpu::BufferPiece,
}

#[derive(blade_macros::ShaderData)]
struct ShaderPathsData {
    globals: GlobalParams,
    t_sprite: gpu::TextureView,
    s_sprite: gpu::Sampler,
    b_path_sprites: gpu::BufferPiece,
}

#[derive(blade_macros::ShaderData)]
struct ShaderUnderlinesData {
    globals: GlobalParams,
    b_underlines: gpu::BufferPiece,
    b_contour_masks: gpu::BufferPiece,
}

#[derive(blade_macros::ShaderData)]
struct ShaderMonoSpritesData {
    globals: GlobalParams,
    gamma_ratios: [f32; 4],
    grayscale_enhanced_contrast: f32,
    t_sprite: gpu::TextureView,
    s_sprite: gpu::Sampler,
    b_mono_sprites: gpu::BufferPiece,
    b_contour_masks: gpu::BufferPiece,
}

#[derive(blade_macros::ShaderData)]
struct ShaderPolySpritesData {
    globals: GlobalParams,
    t_sprite: gpu::TextureView,
    s_sprite: gpu::Sampler,
    b_poly_sprites: gpu::BufferPiece,
    b_contour_masks: gpu::BufferPiece,
}

#[derive(blade_macros::ShaderData)]
struct ShaderSurfacesData {
    globals: GlobalParams,
    surface_locals: SurfaceParams,
    t_y: gpu::TextureView,
    t_cb_cr: gpu::TextureView,
    s_surface: gpu::Sampler,
    b_contour_masks: gpu::BufferPiece,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[repr(C)]
struct PathSprite {
    bounds: Bounds<ScaledPixels>,
}

#[derive(Clone, Debug)]
#[repr(C)]
struct PathRasterizationVertex {
    xy_position: Point<ScaledPixels>,
    st_position: Point<f32>,
    color: Background,
    bounds: Bounds<ScaledPixels>,
    contour_clip: u32,
    contour_pad: u32,
}

#[derive(Clone, Copy)]
enum Pipeline {
    Quads,
    Shadows,
    PathRasterization,
    Paths,
    Underlines,
    MonoSprites,
    PolySprites,
    Surfaces,
}

struct BladePipelines {
    shader: gpu::Shader,
    surface_info: gpu::SurfaceInfo,
    path_sample_count: u32,
    slots: [std::sync::OnceLock<gpu::RenderPipeline>; 8],
}

fn load_shader(gpu: &gpu::Context) -> gpu::Shader {
    #[cfg(all(feature = "precompiled-shaders", target_os = "linux", not(gles)))]
    let shader = {
        static SHADER: gpu::PrecompiledShader =
            include!(concat!(env!("OUT_DIR"), "/gpui-shaders.rs"));
        gpu.try_create_precompiled_shader(&SHADER)
            .expect("fixed GPUI shader capability validation failed")
    };
    #[cfg(not(all(feature = "precompiled-shaders", target_os = "linux", not(gles))))]
    let shader = gpu.create_shader(gpu::ShaderDesc {
        source: include_str!("shaders.wgsl"),
    });
    shader
}

impl BladePipelines {
    fn new(gpu: &gpu::Context, surface_info: gpu::SurfaceInfo, path_sample_count: u32) -> Self {
        log::info!(
            "Initializing Blade pipelines for surface {:?}",
            surface_info
        );
        let shader = load_shader(gpu);
        shader.check_struct_size::<GlobalParams>();
        shader.check_struct_size::<SurfaceParams>();
        shader.check_struct_size::<Quad>();
        shader.check_struct_size::<Shadow>();
        shader.check_struct_size::<PathRasterizationVertex>();
        shader.check_struct_size::<PathSprite>();
        shader.check_struct_size::<Underline>();
        shader.check_struct_size::<MonochromeSprite>();
        shader.check_struct_size::<PolychromeSprite>();

        let pipelines = Self {
            shader,
            surface_info,
            path_sample_count,
            slots: Default::default(),
        };
        if !cfg!(all(feature = "direct-presentation", target_os = "linux")) {
            for kind in [
                Pipeline::Quads, Pipeline::Shadows, Pipeline::PathRasterization,
                Pipeline::Paths, Pipeline::Underlines, Pipeline::MonoSprites,
                Pipeline::PolySprites, Pipeline::Surfaces,
            ] {
                pipelines.get(gpu, kind);
            }
        }
        pipelines
    }

    #[inline]
    fn get(&self, gpu: &gpu::Context, kind: Pipeline) -> &gpu::RenderPipeline {
        self.slots[kind as usize].get_or_init(|| self.compile(gpu, kind))
    }

    fn compile(&self, gpu: &gpu::Context, kind: Pipeline) -> gpu::RenderPipeline {
        use gpu::ShaderData as _;
        let shader = &self.shader;
        let surface_info = self.surface_info;
        let path_sample_count = self.path_sample_count;

        // See https://apoorvaj.io/alpha-compositing-opengl-blending-and-premultiplied-alpha/
        let blend_mode = match surface_info.alpha {
            gpu::AlphaMode::Ignored => gpu::BlendState::ALPHA_BLENDING,
            gpu::AlphaMode::PreMultiplied => gpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING,
            gpu::AlphaMode::PostMultiplied => gpu::BlendState::ALPHA_BLENDING,
        };
        let color_targets = &[gpu::ColorTargetState {
            format: surface_info.format,
            blend: Some(blend_mode),
            write_mask: gpu::ColorWrites::default(),
        }];

        match kind {
            Pipeline::Quads => gpu.create_render_pipeline(gpu::RenderPipelineDesc {
                name: "quads",
                data_layouts: &[&ShaderQuadsData::layout()],
                vertex: shader.at("vs_quad"),
                vertex_fetches: &[],
                primitive: gpu::PrimitiveState {
                    topology: gpu::PrimitiveTopology::TriangleStrip,
                    ..Default::default()
                },
                depth_stencil: None,
                fragment: Some(shader.at("fs_quad")),
                color_targets,
                multisample_state: gpu::MultisampleState::default(),
            }),
            Pipeline::Shadows => gpu.create_render_pipeline(gpu::RenderPipelineDesc {
                name: "shadows",
                data_layouts: &[&ShaderShadowsData::layout()],
                vertex: shader.at("vs_shadow"),
                vertex_fetches: &[],
                primitive: gpu::PrimitiveState {
                    topology: gpu::PrimitiveTopology::TriangleStrip,
                    ..Default::default()
                },
                depth_stencil: None,
                fragment: Some(shader.at("fs_shadow")),
                color_targets,
                multisample_state: gpu::MultisampleState::default(),
            }),
            Pipeline::PathRasterization => gpu.create_render_pipeline(gpu::RenderPipelineDesc {
                name: "path_rasterization",
                data_layouts: &[&ShaderPathRasterizationData::layout()],
                vertex: shader.at("vs_path_rasterization"),
                vertex_fetches: &[],
                primitive: gpu::PrimitiveState {
                    topology: gpu::PrimitiveTopology::TriangleList,
                    ..Default::default()
                },
                depth_stencil: None,
                fragment: Some(shader.at("fs_path_rasterization")),
                // The original implementation was using ADDITIVE blende mode,
                // I don't know why
                // color_targets: &[gpu::ColorTargetState {
                //     format: PATH_TEXTURE_FORMAT,
                //     blend: Some(gpu::BlendState::ADDITIVE),
                //     write_mask: gpu::ColorWrites::default(),
                // }],
                color_targets: &[gpu::ColorTargetState {
                    format: surface_info.format,
                    blend: Some(gpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: gpu::ColorWrites::default(),
                }],
                multisample_state: gpu::MultisampleState {
                    sample_count: path_sample_count,
                    ..Default::default()
                },
            }),
            Pipeline::Paths => gpu.create_render_pipeline(gpu::RenderPipelineDesc {
                name: "paths",
                data_layouts: &[&ShaderPathsData::layout()],
                vertex: shader.at("vs_path"),
                vertex_fetches: &[],
                primitive: gpu::PrimitiveState {
                    topology: gpu::PrimitiveTopology::TriangleStrip,
                    ..Default::default()
                },
                depth_stencil: None,
                fragment: Some(shader.at("fs_path")),
                color_targets: &[gpu::ColorTargetState {
                    format: surface_info.format,
                    blend: Some(gpu::BlendState {
                        color: gpu::BlendComponent::OVER,
                        alpha: gpu::BlendComponent::ADDITIVE,
                    }),
                    write_mask: gpu::ColorWrites::default(),
                }],
                multisample_state: gpu::MultisampleState::default(),
            }),
            Pipeline::Underlines => gpu.create_render_pipeline(gpu::RenderPipelineDesc {
                name: "underlines",
                data_layouts: &[&ShaderUnderlinesData::layout()],
                vertex: shader.at("vs_underline"),
                vertex_fetches: &[],
                primitive: gpu::PrimitiveState {
                    topology: gpu::PrimitiveTopology::TriangleStrip,
                    ..Default::default()
                },
                depth_stencil: None,
                fragment: Some(shader.at("fs_underline")),
                color_targets,
                multisample_state: gpu::MultisampleState::default(),
            }),
            Pipeline::MonoSprites => gpu.create_render_pipeline(gpu::RenderPipelineDesc {
                name: "mono-sprites",
                data_layouts: &[&ShaderMonoSpritesData::layout()],
                vertex: shader.at("vs_mono_sprite"),
                vertex_fetches: &[],
                primitive: gpu::PrimitiveState {
                    topology: gpu::PrimitiveTopology::TriangleStrip,
                    ..Default::default()
                },
                depth_stencil: None,
                fragment: Some(shader.at("fs_mono_sprite")),
                color_targets,
                multisample_state: gpu::MultisampleState::default(),
            }),
            Pipeline::PolySprites => gpu.create_render_pipeline(gpu::RenderPipelineDesc {
                name: "poly-sprites",
                data_layouts: &[&ShaderPolySpritesData::layout()],
                vertex: shader.at("vs_poly_sprite"),
                vertex_fetches: &[],
                primitive: gpu::PrimitiveState {
                    topology: gpu::PrimitiveTopology::TriangleStrip,
                    ..Default::default()
                },
                depth_stencil: None,
                fragment: Some(shader.at("fs_poly_sprite")),
                color_targets,
                multisample_state: gpu::MultisampleState::default(),
            }),
            Pipeline::Surfaces => gpu.create_render_pipeline(gpu::RenderPipelineDesc {
                name: "surfaces",
                data_layouts: &[&ShaderSurfacesData::layout()],
                vertex: shader.at("vs_surface"),
                vertex_fetches: &[],
                primitive: gpu::PrimitiveState {
                    topology: gpu::PrimitiveTopology::TriangleStrip,
                    ..Default::default()
                },
                depth_stencil: None,
                fragment: Some(shader.at("fs_surface")),
                color_targets,
                multisample_state: gpu::MultisampleState::default(),
            }),
        }
    }

    fn destroy(&mut self, gpu: &gpu::Context) {
        for slot in &mut self.slots {
            if let Some(mut pipeline) = slot.take() {
                gpu.destroy_render_pipeline(&mut pipeline);
            }
        }
    }
}

pub struct BladeSurfaceConfig {
    pub size: gpu::Extent,
    pub transparent: bool,
    /// Only a compositor with a viewport can present a smaller backing image
    /// without changing the window's logical bounds or input coordinates.
    pub can_scale: bool,
}

fn half_extent(size: gpu::Extent) -> gpu::Extent {
    gpu::Extent { width: size.width.div_ceil(2), height: size.height.div_ceil(2), depth: 1 }
}

fn configure_surface(
    gpu: &gpu::Context,
    surface: &mut gpu::Surface,
    mut config: gpu::SurfaceConfig,
    can_scale: bool,
) -> Result<(gpu::Extent, gpu::Extent), gpu::GraphicsError> {
    match gpu.reconfigure_surface(surface, config) {
        Ok(size) => return Ok((size, size)),
        Err(gpu::GraphicsError::OutOfDeviceMemory(_)) => {}
        Err(error) => return Err(error),
    }
    // FIFO avoids mailbox buffering. Never request fewer images than the
    // driver permits, even when Wayland mandates four for both modes.
    config.display_sync = gpu::DisplaySync::Block;
    match gpu.reconfigure_surface(surface, config) {
        Ok(size) => {
            log::warn!("GPU memory pressure: using FIFO presentation");
            Ok((size, size))
        }
        Err(gpu::GraphicsError::OutOfDeviceMemory(_)) if can_scale => {
            let viewport = config.size;
            config.size = half_extent(viewport);
            let drawable = gpu.reconfigure_surface(surface, config)?;
            log::warn!("GPU memory pressure: scaling {drawable:?} to {viewport:?}");
            Ok((viewport, drawable))
        }
        Err(error) => Err(error),
    }
}

//Note: we could see some of these fields moved into `BladeContext`
// so that they are shared between windows. E.g. `pipelines`.
// But that is complicated by the fact that pipelines depend on
// the format and alpha mode.
pub struct BladeRenderer {
    gpu: Arc<gpu::Context>,
    surface: gpu::Surface,
    surface_config: gpu::SurfaceConfig,
    drawable: Option<gpu::Extent>,
    can_scale: bool,
    command_encoder: gpu::CommandEncoder,
    last_sync_point: Option<gpu::SyncPoint>,
    pipelines: BladePipelines,
    instance_belt: BufferBelt,
    pipeline_surface_info: gpu::SurfaceInfo,
    atlas: Arc<BladeAtlas>,
    atlas_sampler: gpu::Sampler,
    #[cfg(target_os = "macos")]
    core_video_texture_cache: CVMetalTextureCache,
    path_targets: Option<PathTargets>,
    rendering_parameters: RenderingParameters,
}

impl BladeRenderer {
    pub fn new<I: raw_window_handle::HasWindowHandle + raw_window_handle::HasDisplayHandle>(
        context: &BladeContext,
        window: &I,
        config: BladeSurfaceConfig,
    ) -> anyhow::Result<Self> {
        let mut surface_config = gpu::SurfaceConfig {
            size: config.size,
            usage: gpu::TextureUsage::TARGET,
            display_sync: gpu::DisplaySync::Recent,
            color_space: gpu::ColorSpace::Srgb,
            allow_exclusive_full_screen: false,
            transparent: config.transparent,
        };
        let mut surface = context.gpu.create_surface(window)
            .map_err(|err| anyhow::anyhow!("Failed to create surface: {err:?}"))?;
        let (size, drawable) = match configure_surface(&context.gpu, &mut surface, surface_config, config.can_scale) {
            Ok(sizes) => sizes,
            Err(error) => {
                context.gpu.destroy_surface(&mut surface);
                return Err(error.into());
            }
        };
        surface_config.size = size;
        let rendering_parameters = RenderingParameters::from_env(context);
        let command_encoder = context.gpu.create_command_encoder(gpu::CommandEncoderDesc {
            name: "main",
            buffer_count: 2,
        });
        let pipelines = BladePipelines::new(
            &context.gpu,
            surface.info(),
            rendering_parameters.path_sample_count,
        );
        let instance_belt = BufferBelt::new(BufferBeltDescriptor {
            memory: gpu::Memory::Shared,
            min_chunk_size: 0x1000,
            alignment: 0x40, // Vulkan `minStorageBufferOffsetAlignment` on Intel Xe
        });
        let atlas = Arc::new(BladeAtlas::new(&context.gpu));
        let atlas_sampler = context.gpu.create_sampler(gpu::SamplerDesc {
            name: "path rasterization sampler",
            mag_filter: gpu::FilterMode::Linear,
            min_filter: gpu::FilterMode::Linear,
            ..Default::default()
        });

        #[cfg(target_os = "macos")]
        let core_video_texture_cache = unsafe {
            CVMetalTextureCache::new(
                objc2::rc::Retained::as_ptr(&context.gpu.metal_device()) as *mut _
            )
            .unwrap()
        };

        let pipeline_surface_info = surface.info();
        Ok(Self {
            gpu: Arc::clone(&context.gpu),
            surface,
            surface_config,
            command_encoder,
            pipeline_surface_info,
            last_sync_point: None,
            pipelines,
            instance_belt,
            atlas,
            atlas_sampler,
            #[cfg(target_os = "macos")]
            core_video_texture_cache,
            path_targets: None,
            drawable: Some(drawable),
            can_scale: config.can_scale,
            rendering_parameters,
        })
    }

    fn wait_for_gpu(&mut self) {
        if let Some(last_sp) = self.last_sync_point.take()
            && !self.gpu.wait_for(&last_sp, MAX_FRAME_TIME_MS)
        {
            log::error!("GPU hung");
            #[cfg(target_os = "linux")]
            if self.gpu.device_information().driver_name == "radv" {
                log::error!(
                    "there's a known bug with amdgpu/radv, try setting ZED_PATH_SAMPLE_COUNT=0 as a workaround"
                );
                log::error!(
                    "if that helps you're running into https://github.com/zed-industries/zed/issues/26143"
                );
            }
            log::error!(
                "your device information is: {:?}",
                self.gpu.device_information()
            );
            while !self.gpu.wait_for(&last_sp, MAX_FRAME_TIME_MS) {}
        }
    }

    pub fn update_drawable_size(&mut self, size: Size<DevicePixels>) -> anyhow::Result<()> {
        self.update_drawable_size_impl(size, false)
    }

    /// Like `update_drawable_size` but skips the check that the size has changed. This is useful in
    /// cases like restoring a window from minimization where the size is the same but the
    /// renderer's swap chain needs to be recreated.
    #[cfg_attr(
        any(target_os = "macos", target_os = "linux", target_os = "freebsd"),
        allow(dead_code)
    )]
    pub fn update_drawable_size_even_if_unchanged(&mut self, size: Size<DevicePixels>) -> anyhow::Result<()> {
        self.update_drawable_size_impl(size, true)
    }

    fn update_drawable_size_impl(&mut self, size: Size<DevicePixels>, always_resize: bool) -> anyhow::Result<()> {
        anyhow::ensure!(size.width.0 > 0 && size.height.0 > 0, "Invalid drawable size: {size:?}");
        let gpu_size = gpu::Extent {
            width: size.width.0 as u32,
            height: size.height.0 as u32,
            depth: 1,
        };
        if always_resize || self.drawable.is_none() || gpu_size != self.surface_config.size {
            let mut config = self.surface_config;
            config.size = gpu_size;
            self.reconfigure(config)?;
        }
        Ok(())
    }

    pub fn update_transparency(&mut self, transparent: bool) -> anyhow::Result<()> {
        if transparent != self.surface_config.transparent || self.drawable.is_none() {
            let mut config = self.surface_config;
            config.transparent = transparent;
            self.reconfigure(config)?;
        }
        Ok(())
    }

    fn reconfigure(&mut self, mut config: gpu::SurfaceConfig) -> anyhow::Result<()> {
        self.wait_for_gpu();
        // Release obsolete intermediate/MSAA images before allocating a new
        // swapchain. Vulkan also waits for presentation completion before
        // releasing its old swapchain images.
        if let Some(targets) = self.path_targets.take() {
            targets.destroy(&self.gpu);
        }
        self.drawable = None;
        let (viewport, drawable) = configure_surface(&self.gpu, &mut self.surface, config, self.can_scale)
            .with_context(|| format!("reconfigure drawable {}x{}, transparent={}", config.size.width, config.size.height, config.transparent))?;
        config.size = viewport;
        if self.surface.info() != self.pipeline_surface_info {
            self.pipelines.destroy(&self.gpu);
            self.pipelines = BladePipelines::new(
                &self.gpu, self.surface.info(), self.rendering_parameters.path_sample_count,
            );
            self.pipeline_surface_info = self.surface.info();
        }
        self.drawable = Some(drawable);
        self.surface_config = config;
        Ok(())
    }

    #[cfg_attr(
        any(target_os = "macos", feature = "wayland", target_os = "windows"),
        allow(dead_code)
    )]
    pub fn viewport_size(&self) -> gpu::Extent {
        self.surface_config.size
    }

    #[cfg(feature = "wayland")]
    pub fn is_scaled(&self) -> bool {
        self.drawable.is_some_and(|size| size != self.surface_config.size)
    }

    pub fn sprite_atlas(&self) -> &Arc<BladeAtlas> {
        &self.atlas
    }

    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub fn gpu_specs(&self) -> GpuSpecs {
        let info = self.gpu.device_information();

        GpuSpecs {
            is_software_emulated: info.is_software_emulated,
            device_name: info.device_name.clone(),
            driver_name: info.driver_name.clone(),
            driver_info: info.driver_info.clone(),
        }
    }

    #[cfg(target_os = "macos")]
    pub fn layer(&self) -> metal::MetalLayer {
        unsafe { foreign_types::ForeignType::from_ptr(self.layer_ptr()) }
    }

    #[cfg(target_os = "macos")]
    pub fn layer_ptr(&self) -> *mut metal::CAMetalLayer {
        objc2::rc::Retained::as_ptr(&self.surface.metal_layer()) as *mut _
    }

    #[profiling::function]
    fn draw_paths_to_intermediate(
        &mut self,
        targets: PathTargets,
        paths: &[Path<ScaledPixels>],
        width: f32,
        height: f32,
        b_contour_masks: gpu::BufferPiece,
        contour_word_count: u32,
    ) {
        self.command_encoder.init_texture(targets.texture);
        if let Some(msaa_texture) = targets.msaa_texture {
            self.command_encoder.init_texture(msaa_texture);
        }

        let target = if let Some(msaa_view) = targets.msaa_view {
            gpu::RenderTarget {
                view: msaa_view,
                init_op: gpu::InitOp::Clear(gpu::TextureColor::TransparentBlack),
                finish_op: gpu::FinishOp::ResolveTo(targets.view),
            }
        } else {
            gpu::RenderTarget {
                view: targets.view,
                init_op: gpu::InitOp::Clear(gpu::TextureColor::TransparentBlack),
                finish_op: gpu::FinishOp::Store,
            }
        };
        if let mut pass = self.command_encoder.render(
            "rasterize paths",
            gpu::RenderTargetSet {
                colors: &[target],
                depth_stencil: None,
            },
        ) {
            let globals = GlobalParams {
                viewport_size: [width, height],
                pixel_scale: [width / targets.extent.width as f32, height / targets.extent.height as f32],
                premultiplied_alpha: 0,
                pad: contour_word_count,
            };
            let mut encoder = pass.with(self.pipelines.get(&self.gpu, Pipeline::PathRasterization));

            let mut vertices = Vec::new();
            for path in paths {
                vertices.extend(path.vertices.iter().map(|v| PathRasterizationVertex {
                    xy_position: v.xy_position,
                    st_position: v.st_position,
                    color: path.color,
                    bounds: path.clipped_bounds(),
                    contour_clip: path.contour_clip,
                    contour_pad: 0,
                }));
            }
            let vertex_buf = unsafe { self.instance_belt.alloc_typed(&vertices, &self.gpu) };
            encoder.bind(
                0,
                &ShaderPathRasterizationData {
                    b_contour_masks,
                    globals,
                    b_path_vertices: vertex_buf,
                },
            );
            encoder.draw(0, vertices.len() as u32, 0, 1);
        }
    }

    pub fn destroy(&mut self) {
        self.wait_for_gpu();
        self.atlas.destroy();
        self.gpu.destroy_sampler(self.atlas_sampler);
        self.instance_belt.destroy(&self.gpu);
        self.gpu.destroy_command_encoder(&mut self.command_encoder);
        self.pipelines.destroy(&self.gpu);
        self.gpu.destroy_surface(&mut self.surface);
        if let Some(targets) = self.path_targets.take() {
            targets.destroy(&self.gpu);
        }
    }

    pub fn draw(&mut self, scene: &Scene) -> anyhow::Result<()> {
        if let Some(error) = scene.contour_mask_error() {
            anyhow::bail!("contour frame refused: {error}");
        }
        let drawable = self.drawable.ok_or(gpu::GraphicsError::SurfaceNotConfigured)?;
        if !scene.paths.is_empty() && self.path_targets.is_none() {
            let requested = self.rendering_parameters.path_sample_count;
            let targets = PathTargets::new(&self.gpu, self.surface.info().format, drawable, requested)?;
            let samples = if targets.msaa_view.is_some() { requested } else { 1 };
            if self.pipelines.path_sample_count != samples {
                // The old target was retired by reconfigure after wait_for_gpu.
                let slot = &mut self.pipelines.slots[Pipeline::PathRasterization as usize];
                if let Some(mut pipeline) = slot.take() {
                    self.gpu.destroy_render_pipeline(&mut pipeline);
                }
                self.pipelines.path_sample_count = samples;
            }
            self.path_targets = Some(targets);
        }
        // Acquire before starting commands or mutating atlas/belt state.
        let frame = {
            profiling::scope!("acquire frame");
            self.surface.acquire_frame()?
        };
        let contour_word_count = scene.contour_mask_words().len() as u32;
        let b_contour_masks = unsafe {
            self.instance_belt
                .alloc_typed(scene.contour_mask_words(), &self.gpu)
        };
        self.command_encoder.start();
        self.atlas.before_frame(&mut self.command_encoder);

        self.command_encoder.init_texture(frame.texture());

        let globals = GlobalParams {
            viewport_size: [
                self.surface_config.size.width as f32,
                self.surface_config.size.height as f32,
            ],
            pixel_scale: [
                self.surface_config.size.width as f32 / drawable.width as f32,
                self.surface_config.size.height as f32 / drawable.height as f32,
            ],
            premultiplied_alpha: match self.surface.info().alpha {
                gpu::AlphaMode::Ignored | gpu::AlphaMode::PostMultiplied => 0,
                gpu::AlphaMode::PreMultiplied => 1,
            },
            pad: contour_word_count,
        };

        let mut pass = self.command_encoder.render(
            "main",
            gpu::RenderTargetSet {
                colors: &[gpu::RenderTarget {
                    view: frame.texture_view(),
                    init_op: gpu::InitOp::Clear(gpu::TextureColor::TransparentBlack),
                    finish_op: gpu::FinishOp::Store,
                }],
                depth_stencil: None,
            },
        );

        profiling::scope!("render pass");
        for batch in scene.batches() {
            match batch {
                PrimitiveBatch::Quads(quads) => {
                    let instance_buf = unsafe { self.instance_belt.alloc_typed(quads, &self.gpu) };
                    let mut encoder = pass.with(self.pipelines.get(&self.gpu, Pipeline::Quads));
                    encoder.bind(
                        0,
                        &ShaderQuadsData {
                            b_contour_masks,
                            globals,
                            b_quads: instance_buf,
                        },
                    );
                    encoder.draw(0, 4, 0, quads.len() as u32);
                }
                PrimitiveBatch::Shadows(shadows) => {
                    let instance_buf =
                        unsafe { self.instance_belt.alloc_typed(shadows, &self.gpu) };
                    let mut encoder = pass.with(self.pipelines.get(&self.gpu, Pipeline::Shadows));
                    encoder.bind(
                        0,
                        &ShaderShadowsData {
                            b_contour_masks,
                            globals,
                            b_shadows: instance_buf,
                        },
                    );
                    encoder.draw(0, 4, 0, shadows.len() as u32);
                }
                PrimitiveBatch::Paths(paths) => {
                    let Some(first_path) = paths.first() else {
                        continue;
                    };
                    let targets = self.path_targets.expect("nonempty path batch prepared before acquire");
                    drop(pass);
                    self.draw_paths_to_intermediate(
                        targets,
                        paths,
                        self.surface_config.size.width as f32,
                        self.surface_config.size.height as f32,
                        b_contour_masks,
                        contour_word_count,
                    );
                    pass = self.command_encoder.render(
                        "main",
                        gpu::RenderTargetSet {
                            colors: &[gpu::RenderTarget {
                                view: frame.texture_view(),
                                init_op: gpu::InitOp::Load,
                                finish_op: gpu::FinishOp::Store,
                            }],
                            depth_stencil: None,
                        },
                    );
                    let mut encoder = pass.with(self.pipelines.get(&self.gpu, Pipeline::Paths));
                    // When copying paths from the intermediate texture to the drawable,
                    // each pixel must only be copied once, in case of transparent paths.
                    //
                    // If all paths have the same draw order, then their bounds are all
                    // disjoint, so we can copy each path's bounds individually. If this
                    // batch combines different draw orders, we perform a single copy
                    // for a minimal spanning rect.
                    let sprites = if paths.last().unwrap().order == first_path.order {
                        paths
                            .iter()
                            .map(|path| PathSprite {
                                bounds: path.clipped_bounds(),
                            })
                            .collect()
                    } else {
                        let mut bounds = first_path.clipped_bounds();
                        for path in paths.iter().skip(1) {
                            bounds = bounds.union(&path.clipped_bounds());
                        }
                        vec![PathSprite { bounds }]
                    };
                    let instance_buf =
                        unsafe { self.instance_belt.alloc_typed(&sprites, &self.gpu) };
                    encoder.bind(
                        0,
                        &ShaderPathsData {
                            globals,
                            t_sprite: targets.view,
                            s_sprite: self.atlas_sampler,
                            b_path_sprites: instance_buf,
                        },
                    );
                    encoder.draw(0, 4, 0, sprites.len() as u32);
                }
                PrimitiveBatch::Underlines(underlines) => {
                    let instance_buf =
                        unsafe { self.instance_belt.alloc_typed(underlines, &self.gpu) };
                    let mut encoder = pass.with(self.pipelines.get(&self.gpu, Pipeline::Underlines));
                    encoder.bind(
                        0,
                        &ShaderUnderlinesData {
                            b_contour_masks,
                            globals,
                            b_underlines: instance_buf,
                        },
                    );
                    encoder.draw(0, 4, 0, underlines.len() as u32);
                }
                PrimitiveBatch::MonochromeSprites {
                    texture_id,
                    sprites,
                } => {
                    let tex_info = self.atlas.get_texture_info(texture_id);
                    let instance_buf =
                        unsafe { self.instance_belt.alloc_typed(sprites, &self.gpu) };
                    let mut encoder = pass.with(self.pipelines.get(&self.gpu, Pipeline::MonoSprites));
                    encoder.bind(
                        0,
                        &ShaderMonoSpritesData {
                            b_contour_masks,
                            globals,
                            gamma_ratios: self.rendering_parameters.gamma_ratios,
                            grayscale_enhanced_contrast: self
                                .rendering_parameters
                                .grayscale_enhanced_contrast,
                            t_sprite: tex_info.raw_view,
                            s_sprite: self.atlas_sampler,
                            b_mono_sprites: instance_buf,
                        },
                    );
                    encoder.draw(0, 4, 0, sprites.len() as u32);
                }
                PrimitiveBatch::PolychromeSprites {
                    texture_id,
                    sprites,
                } => {
                    let tex_info = self.atlas.get_texture_info(texture_id);
                    let instance_buf =
                        unsafe { self.instance_belt.alloc_typed(sprites, &self.gpu) };
                    let mut encoder = pass.with(self.pipelines.get(&self.gpu, Pipeline::PolySprites));
                    encoder.bind(
                        0,
                        &ShaderPolySpritesData {
                            b_contour_masks,
                            globals,
                            t_sprite: tex_info.raw_view,
                            s_sprite: self.atlas_sampler,
                            b_poly_sprites: instance_buf,
                        },
                    );
                    encoder.draw(0, 4, 0, sprites.len() as u32);
                }
                PrimitiveBatch::Surfaces(surfaces) => {
                    let mut _encoder = pass.with(self.pipelines.get(&self.gpu, Pipeline::Surfaces));

                    for surface in surfaces {
                        #[cfg(not(target_os = "macos"))]
                        {
                            let _ = surface;
                            continue;
                        };

                        #[cfg(target_os = "macos")]
                        {
                            let (t_y, t_cb_cr) = unsafe {
                                use core_foundation::base::TCFType as _;
                                use std::ptr;

                                assert_eq!(
                                        surface.image_buffer.get_pixel_format(),
                                        core_video::pixel_buffer::kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
                                    );

                                let y_texture = self
                                    .core_video_texture_cache
                                    .create_texture_from_image(
                                        surface.image_buffer.as_concrete_TypeRef(),
                                        ptr::null(),
                                        metal::MTLPixelFormat::R8Unorm,
                                        surface.image_buffer.get_width_of_plane(0),
                                        surface.image_buffer.get_height_of_plane(0),
                                        0,
                                    )
                                    .unwrap();
                                let cb_cr_texture = self
                                    .core_video_texture_cache
                                    .create_texture_from_image(
                                        surface.image_buffer.as_concrete_TypeRef(),
                                        ptr::null(),
                                        metal::MTLPixelFormat::RG8Unorm,
                                        surface.image_buffer.get_width_of_plane(1),
                                        surface.image_buffer.get_height_of_plane(1),
                                        1,
                                    )
                                    .unwrap();
                                (
                                    gpu::TextureView::from_metal_texture(
                                        &objc2::rc::Retained::retain(
                                            foreign_types::ForeignTypeRef::as_ptr(
                                                y_texture.as_texture_ref(),
                                            )
                                                as *mut objc2::runtime::ProtocolObject<
                                                    dyn objc2_metal::MTLTexture,
                                                >,
                                        )
                                        .unwrap(),
                                        gpu::TexelAspects::COLOR,
                                    ),
                                    gpu::TextureView::from_metal_texture(
                                        &objc2::rc::Retained::retain(
                                            foreign_types::ForeignTypeRef::as_ptr(
                                                cb_cr_texture.as_texture_ref(),
                                            )
                                                as *mut objc2::runtime::ProtocolObject<
                                                    dyn objc2_metal::MTLTexture,
                                                >,
                                        )
                                        .unwrap(),
                                        gpu::TexelAspects::COLOR,
                                    ),
                                )
                            };

                            _encoder.bind(
                                0,
                                &ShaderSurfacesData {
                                    b_contour_masks,
                                    globals,
                                    surface_locals: SurfaceParams {
                                        bounds: surface.bounds.into(),
                                        content_mask: surface.content_mask.bounds.into(),
                                        contour_clip: surface.contour_clip,
                                        contour_pad: surface.contour_pad,
                                    },
                                    t_y,
                                    t_cb_cr,
                                    s_surface: self.atlas_sampler,
                                },
                            );

                            _encoder.draw(0, 4, 0, 1);
                        }
                    }
                }
            }
        }
        drop(pass);

        self.command_encoder.present(frame);
        let sync_point = self.gpu.submit(&mut self.command_encoder);

        profiling::scope!("finish");
        self.instance_belt.flush(&sync_point);
        self.atlas.after_frame(&sync_point);

        self.wait_for_gpu();
        self.last_sync_point = Some(sync_point);
        Ok(())
    }
}

fn create_path_intermediate_texture(
    gpu: &gpu::Context,
    format: gpu::TextureFormat,
    width: u32,
    height: u32,
) -> Result<(gpu::Texture, gpu::TextureView), gpu::GraphicsError> {
    let texture = gpu.try_create_texture(gpu::TextureDesc {
        name: "path intermediate",
        format,
        size: gpu::Extent {
            width,
            height,
            depth: 1,
        },
        array_layer_count: 1,
        mip_level_count: 1,
        sample_count: 1,
        dimension: gpu::TextureDimension::D2,
        usage: gpu::TextureUsage::COPY | gpu::TextureUsage::RESOURCE | gpu::TextureUsage::TARGET,
        external: None,
    })?;
    let texture_view = match gpu.try_create_texture_view(
        texture,
        gpu::TextureViewDesc {
            name: "path intermediate view",
            format,
            dimension: gpu::ViewDimension::D2,
            subresources: &Default::default(),
        },
    ) {
        Ok(view) => view,
        Err(error) => {
            gpu.destroy_texture(texture);
            return Err(error.into());
        }
    };
    Ok((texture, texture_view))
}

fn create_msaa_texture_if_needed(
    gpu: &gpu::Context,
    format: gpu::TextureFormat,
    width: u32,
    height: u32,
    sample_count: u32,
) -> Result<Option<(gpu::Texture, gpu::TextureView)>, gpu::GraphicsError> {
    if sample_count <= 1 {
        return Ok(None);
    }
    let texture_msaa = gpu.try_create_texture(gpu::TextureDesc {
        name: "path intermediate msaa",
        format,
        size: gpu::Extent {
            width,
            height,
            depth: 1,
        },
        array_layer_count: 1,
        mip_level_count: 1,
        sample_count,
        dimension: gpu::TextureDimension::D2,
        usage: gpu::TextureUsage::TARGET,
        external: None,
    })?;
    let texture_view_msaa = match gpu.try_create_texture_view(
        texture_msaa,
        gpu::TextureViewDesc {
            name: "path intermediate msaa view",
            format,
            dimension: gpu::ViewDimension::D2,
            subresources: &Default::default(),
        },
    ) {
        Ok(view) => view,
        Err(error) => {
            gpu.destroy_texture(texture_msaa);
            return Err(error.into());
        }
    };
    Ok(Some((texture_msaa, texture_view_msaa)))
}

/// A set of parameters that can be set using a corresponding environment variable.
struct RenderingParameters {
    // Env var: ZED_PATH_SAMPLE_COUNT
    // workaround for https://github.com/zed-industries/zed/issues/26143
    path_sample_count: u32,

    // Env var: ZED_FONTS_GAMMA
    // Allowed range [1.0, 2.2], other values are clipped
    // Default: 1.8
    gamma_ratios: [f32; 4],
    // Env var: ZED_FONTS_GRAYSCALE_ENHANCED_CONTRAST
    // Allowed range: [0.0, ..), other values are clipped
    // Default: 1.0
    grayscale_enhanced_contrast: f32,
}

impl RenderingParameters {
    fn from_env(context: &BladeContext) -> Self {
        use std::env;

        let path_sample_count = env::var("ZED_PATH_SAMPLE_COUNT")
            .ok()
            .and_then(|v| v.parse().ok())
            .or_else(|| {
                [4, 2, 1]
                    .into_iter()
                    .find(|&n| (context.gpu.capabilities().sample_count_mask & n) != 0)
            })
            .unwrap_or(1);
        let gamma = env::var("ZED_FONTS_GAMMA")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1.8_f32)
            .clamp(1.0, 2.2);
        let gamma_ratios = Self::get_gamma_ratios(gamma);
        let grayscale_enhanced_contrast = env::var("ZED_FONTS_GRAYSCALE_ENHANCED_CONTRAST")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1.0_f32)
            .max(0.0);

        Self {
            path_sample_count,
            gamma_ratios,
            grayscale_enhanced_contrast,
        }
    }

    // Gamma ratios for brightening/darkening edges for better contrast
    // https://github.com/microsoft/terminal/blob/1283c0f5b99a2961673249fa77c6b986efb5086c/src/renderer/atlas/dwrite.cpp#L50
    fn get_gamma_ratios(gamma: f32) -> [f32; 4] {
        const GAMMA_INCORRECT_TARGET_RATIOS: [[f32; 4]; 13] = [
            [0.0000 / 4.0, 0.0000 / 4.0, 0.0000 / 4.0, 0.0000 / 4.0], // gamma = 1.0
            [0.0166 / 4.0, -0.0807 / 4.0, 0.2227 / 4.0, -0.0751 / 4.0], // gamma = 1.1
            [0.0350 / 4.0, -0.1760 / 4.0, 0.4325 / 4.0, -0.1370 / 4.0], // gamma = 1.2
            [0.0543 / 4.0, -0.2821 / 4.0, 0.6302 / 4.0, -0.1876 / 4.0], // gamma = 1.3
            [0.0739 / 4.0, -0.3963 / 4.0, 0.8167 / 4.0, -0.2287 / 4.0], // gamma = 1.4
            [0.0933 / 4.0, -0.5161 / 4.0, 0.9926 / 4.0, -0.2616 / 4.0], // gamma = 1.5
            [0.1121 / 4.0, -0.6395 / 4.0, 1.1588 / 4.0, -0.2877 / 4.0], // gamma = 1.6
            [0.1300 / 4.0, -0.7649 / 4.0, 1.3159 / 4.0, -0.3080 / 4.0], // gamma = 1.7
            [0.1469 / 4.0, -0.8911 / 4.0, 1.4644 / 4.0, -0.3234 / 4.0], // gamma = 1.8
            [0.1627 / 4.0, -1.0170 / 4.0, 1.6051 / 4.0, -0.3347 / 4.0], // gamma = 1.9
            [0.1773 / 4.0, -1.1420 / 4.0, 1.7385 / 4.0, -0.3426 / 4.0], // gamma = 2.0
            [0.1908 / 4.0, -1.2652 / 4.0, 1.8650 / 4.0, -0.3476 / 4.0], // gamma = 2.1
            [0.2031 / 4.0, -1.3864 / 4.0, 1.9851 / 4.0, -0.3501 / 4.0], // gamma = 2.2
        ];

        const NORM13: f32 = ((0x10000 as f64) / (255.0 * 255.0) * 4.0) as f32;
        const NORM24: f32 = ((0x100 as f64) / (255.0) * 4.0) as f32;

        let index = ((gamma * 10.0).round() as usize).clamp(10, 22) - 10;
        let ratios = GAMMA_INCORRECT_TARGET_RATIOS[index];

        [
            ratios[0] * NORM13,
            ratios[1] * NORM24,
            ratios[2] * NORM13,
            ratios[3] * NORM24,
        ]
    }
}

#[cfg(test)]
#[path = "atlas_sampling_tests.rs"]
mod atlas_sampling_tests;
