// This list is the closed set of BladePipelines::new entry points and
// ShaderData layouts. Runtime pipeline creation compares every binding name,
// order, kind and inline size against it; shader.check_struct_size still checks
// every existing host structure. The generator rejects uncovered WGSL entry
// points, overrides, binding arrays and vertex fetch inputs at build time.
use blade_graphics::{shader_build::{self, Pipeline}, ShaderBinding as Binding, ShaderDataLayout};
use std::{env, fs::File, io::{BufWriter, Write}, path::PathBuf};

pub fn compile(source: &str) {
    let globals = ("globals", Binding::Plain { size: 24 });
    let contour = ("b_contour_masks", Binding::Buffer);
    let texture = ("t_sprite", Binding::Texture);
    let sampler = ("s_sprite", Binding::Sampler);
    let pipeline = |vertex, fragment, bindings| Pipeline {
        vertex,
        fragment,
        layout: ShaderDataLayout { bindings },
    };
    let pipelines = [
        pipeline("vs_quad", "fs_quad", vec![globals, ("b_quads", Binding::Buffer), contour]),
        pipeline("vs_shadow", "fs_shadow", vec![globals, ("b_shadows", Binding::Buffer), contour]),
        pipeline("vs_path_rasterization", "fs_path_rasterization",
            vec![globals, ("b_path_vertices", Binding::Buffer), contour]),
        pipeline("vs_path", "fs_path",
            vec![globals, texture, sampler, ("b_path_sprites", Binding::Buffer)]),
        pipeline("vs_underline", "fs_underline", vec![globals, ("b_underlines", Binding::Buffer), contour]),
        pipeline("vs_mono_sprite", "fs_mono_sprite", vec![
            globals,
            ("gamma_ratios", Binding::Plain { size: 16 }),
            ("grayscale_enhanced_contrast", Binding::Plain { size: 4 }),
            texture, sampler, ("b_mono_sprites", Binding::Buffer), contour,
        ]),
        pipeline("vs_poly_sprite", "fs_poly_sprite",
            vec![globals, texture, sampler, ("b_poly_sprites", Binding::Buffer), contour]),
        pipeline("vs_surface", "fs_surface", vec![
            globals,
            ("surface_locals", Binding::Plain { size: 40 }),
            ("t_y", Binding::Texture), ("t_cb_cr", Binding::Texture),
            ("s_surface", Binding::Sampler), contour,
        ]),
    ];
    let path = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("gpui-shaders.rs");
    let mut file = BufWriter::new(File::create(path).expect("creating fixed shader output"));
    shader_build::compile(source, &pipelines, &mut file).expect("generating fixed GPUI shaders");
    file.flush().expect("flushing fixed GPUI shaders");
}
