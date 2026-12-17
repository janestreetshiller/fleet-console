use super::*;
use crate::{AtlasTextureId, AtlasTextureKind, AtlasTile, ContentMask, TileId, point, size};
use gpu::ShaderData as _;

/// Runs the production sprite shader, not a CPU copy of its filtering math.
#[test]
#[ignore = "requires native Blade GPU"]
fn enlarged_image_sampling_stays_inside_its_tile() {
    let gpu = unsafe { gpu::Context::init(gpu::ContextDesc::default()) }
        .expect("native offscreen Blade context");
    let shader = load_shader(&gpu);
    shader.check_struct_size::<GlobalParams>();
    shader.check_struct_size::<PolychromeSprite>();
    let format = gpu::TextureFormat::Bgra8Unorm;
    let mut pipeline = gpu.create_render_pipeline(gpu::RenderPipelineDesc {
        name: "atlas sampling regression",
        data_layouts: &[&ShaderPolySpritesData::layout()],
        vertex: shader.at("vs_poly_sprite"),
        vertex_fetches: &[],
        primitive: gpu::PrimitiveState {
            topology: gpu::PrimitiveTopology::TriangleStrip,
            ..Default::default()
        },
        depth_stencil: None,
        fragment: Some(shader.at("fs_poly_sprite")),
        color_targets: &[gpu::ColorTargetState {
            format,
            blend: None,
            write_mask: gpu::ColorWrites::default(),
        }],
        multisample_state: gpu::MultisampleState::default(),
    });
    let sampler = gpu.create_sampler(gpu::SamplerDesc {
        name: "linear atlas sampler",
        mag_filter: gpu::FilterMode::Linear,
        min_filter: gpu::FilterMode::Linear,
        ..Default::default()
    });
    let mut results = Vec::new();
    for tile_side in [2, 1] {
        let extent = |side| gpu::Extent {
            width: side,
            height: side,
            depth: 1,
        };
        let texture = |name, side, usage| {
            gpu.create_texture(gpu::TextureDesc {
                name,
                format,
                size: extent(side),
                array_layer_count: 1,
                mip_level_count: 1,
                sample_count: 1,
                dimension: gpu::TextureDimension::D2,
                usage,
                external: None,
            })
        };
        let atlas = texture(
            "initialized contrasting atlas",
            4,
            gpu::TextureUsage::COPY | gpu::TextureUsage::RESOURCE,
        );
        let output = texture(
            "enlarged tile",
            32,
            gpu::TextureUsage::COPY | gpu::TextureUsage::TARGET,
        );
        let view = |texture| {
            gpu.create_texture_view(
                texture,
                gpu::TextureViewDesc {
                    name: "sampling fixture view",
                    format,
                    dimension: gpu::ViewDimension::D2,
                    subresources: &Default::default(),
                },
            )
        };
        let atlas_view = view(atlas);
        let output_view = view(output);
        let upload = gpu.create_buffer(gpu::BufferDesc {
            name: "initialized atlas upload",
            size: 256 * 4,
            memory: gpu::Memory::Shared,
        });
        unsafe {
            let bytes = std::slice::from_raw_parts_mut(upload.data(), 256 * 4);
            bytes.fill(0);
            for y in 0..4 {
                for x in 0..4 {
                    let owned = (1..1 + tile_side).contains(&x) && (1..1 + tile_side).contains(&y);
                    let color = if owned {
                        [64, 64, 64, 255]
                    } else {
                        [255, 0, 255, 255]
                    };
                    bytes[y * 256 + x * 4..y * 256 + x * 4 + 4].copy_from_slice(&color);
                }
            }
        }
        gpu.sync_buffer(upload);
        let readback = gpu.create_buffer(gpu::BufferDesc {
            name: "tile pixels readback",
            size: 256 * 32,
            memory: gpu::Memory::Shared,
        });
        // All fields have valid zero representations; zero initialization also
        // keeps the Rust bool's shader-visible alignment bytes initialized.
        let mut sprite: PolychromeSprite = unsafe { std::mem::zeroed() };
        sprite.opacity = 1.0;
        sprite.bounds = Bounds::new(
            point(ScaledPixels(0.0), ScaledPixels(0.0)),
            size(ScaledPixels(32.0), ScaledPixels(32.0)),
        );
        sprite.content_mask = ContentMask {
            bounds: sprite.bounds,
        };
        sprite.tile = AtlasTile {
            texture_id: AtlasTextureId {
                index: 0,
                kind: AtlasTextureKind::Polychrome,
            },
            tile_id: TileId(0),
            padding: 0,
            bounds: Bounds::new(
                point(DevicePixels(1), DevicePixels(1)),
                size(
                    DevicePixels(tile_side as i32),
                    DevicePixels(tile_side as i32),
                ),
            ),
        };
        let mut instances = BufferBelt::new(BufferBeltDescriptor {
            memory: gpu::Memory::Shared,
            min_chunk_size: 0x1000,
            alignment: 0x100,
        });
        let sprite_buffer = unsafe { instances.alloc_typed(&[sprite], &gpu) };
        let masks = unsafe { instances.alloc_typed(&[0_u32; 4], &gpu) };
        let mut commands = gpu.create_command_encoder(gpu::CommandEncoderDesc {
            name: "tile sampling regression",
            buffer_count: 1,
        });
        commands.start();
        commands.init_texture(atlas);
        commands.init_texture(output);
        {
            let mut transfer = commands.transfer("initialize entire atlas");
            transfer.copy_buffer_to_texture(upload.into(), 256, atlas.into(), extent(4));
        }
        {
            let mut pass = commands.render(
                "enlarge owned tile",
                gpu::RenderTargetSet {
                    colors: &[gpu::RenderTarget {
                        view: output_view,
                        init_op: gpu::InitOp::Clear(gpu::TextureColor::TransparentBlack),
                        finish_op: gpu::FinishOp::Store,
                    }],
                    depth_stencil: None,
                },
            );
            let mut draw = pass.with(&pipeline);
            draw.bind(
                0,
                &ShaderPolySpritesData {
                    globals: GlobalParams {
                        viewport_size: [32.0, 32.0],
                        pixel_scale: [1.0, 1.0],
                        premultiplied_alpha: 0,
                        pad: 4,
                    },
                    t_sprite: atlas_view,
                    s_sprite: sampler,
                    b_poly_sprites: sprite_buffer,
                    b_contour_masks: masks,
                },
            );
            draw.draw(0, 4, 0, 1);
        }
        {
            let mut transfer = commands.transfer("read all enlarged pixels");
            transfer.copy_texture_to_buffer(output.into(), readback.into(), 256, extent(32));
        }
        let sync = gpu.submit(&mut commands);
        instances.flush(&sync);
        assert!(
            gpu.wait_for(&sync, MAX_FRAME_TIME_MS),
            "bounded GPU readback wait"
        );
        let mut pixels = Vec::with_capacity(32 * 32);
        unsafe {
            let bytes = std::slice::from_raw_parts(readback.data(), 256 * 32);
            for y in 0..32 {
                for x in 0..32 {
                    let offset = y * 256 + x * 4;
                    pixels.push(<[u8; 4]>::try_from(&bytes[offset..offset + 4]).unwrap());
                }
            }
        }
        results.push((tile_side, pixels));
        instances.destroy(&gpu);
        gpu.destroy_command_encoder(&mut commands);
        gpu.destroy_buffer(upload);
        gpu.destroy_buffer(readback);
        gpu.destroy_texture_view(atlas_view);
        gpu.destroy_texture_view(output_view);
        gpu.destroy_texture(atlas);
        gpu.destroy_texture(output);
    }
    gpu.destroy_sampler(sampler);
    gpu.destroy_render_pipeline(&mut pipeline);
    for (tile_side, pixels) in results {
        for (index, pixel) in pixels.iter().enumerate() {
            assert!(
                pixel
                    .iter()
                    .zip([64_u8, 64, 64, 255])
                    .all(|(&actual, expected)| actual.abs_diff(expected) <= 1),
                "{tile_side}x{tile_side} tile pixel ({}, {}): {pixel:?}",
                index % 32,
                index / 32
            );
        }
    }
}
