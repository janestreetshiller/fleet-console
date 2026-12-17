//! Build-only specialization of Blade's immutable, override-free shader path.
//! Uses the published binding/location helpers and Vulkan writer policy at its
//! common SPIR-V 1.3 baseline; no alternate shader math or hand-maintained words.

use crate::{Shader, ShaderDataLayout};
use naga::{back::spv, valid};
use std::{collections::BTreeSet, io::{self, Write}};

pub struct Pipeline<'a> {
    pub vertex: &'a str,
    pub fragment: &'a str,
    pub layout: ShaderDataLayout,
}

// Mesa can expand the nested contour loops into large fragments while opening
// the first window. Keep those loops compact in the fixed Vulkan shaders.
fn discourage_loop_unrolling(words: &mut [u32]) {
    const HEADER_WORDS: usize = 5;
    const OP_LOOP_MERGE: u32 = 246;
    const DONT_UNROLL: u32 = 0x2;
    let mut instructions = &mut words[HEADER_WORDS..];
    while let Some(&head) = instructions.first() {
        let word_count = (head >> 16) as usize;
        assert!(word_count > 0, "SPIR-V instruction must have a word count");
        let (instruction, rest) = instructions.split_at_mut(word_count);
        if (head & 0xffff) == OP_LOOP_MERGE && instruction[3] == 0 {
            instruction[3] = DONT_UNROLL;
        }
        instructions = rest;
    }
}

/// Writes a Rust expression of type `blade_graphics::PrecompiledShader`.
/// The expression contains aligned, native u32 constants, not a decoded cache.
/// Unexpected overrides, vertex-fetch inputs, binding arrays, or entry points
/// fail the build instead of silently narrowing the supported shader set.
pub fn compile(source: &str, pipelines: &[Pipeline<'_>], mut output: impl Write) -> io::Result<()> {
    let module = naga::front::wgsl::parse_str(source).unwrap_or_else(|error| {
        error.emit_to_stderr(source);
        panic!("WGSL compilation failed");
    });
    assert!(module.overrides.is_empty(), "fixed shaders cannot contain overrides");
    assert!(!module.types.iter().any(|(_, ty)| matches!(ty.inner,
        naga::TypeInner::BindingArray { .. })), "fixed shaders cannot contain binding arrays");
    let flags = valid::ValidationFlags::all() ^ valid::ValidationFlags::BINDINGS;
    let capabilities = [
        valid::Capabilities::empty(),
        valid::Capabilities::RAY_QUERY
            | valid::Capabilities::SAMPLED_TEXTURE_AND_STORAGE_BUFFER_ARRAY_NON_UNIFORM_INDEXING,
    ];
    // Validate the complete module for BOTH capability classes accepted by
    // Blade's device validator, not just for the build host's GPU. Thus shaders
    // requiring additional capabilities cannot silently remove device coverage.
    let infos = capabilities.map(|caps| {
        valid::Validator::new(flags, caps).validate(&module).unwrap_or_else(|error| {
            crate::util::emit_annotated_error(&error, "shaders.wgsl", source);
            panic!("fixed WGSL failed device-capability validation");
        })
    });
    let mut covered = BTreeSet::new();
    writeln!(output, "{{")?;
    for (pipeline_index, pipeline) in pipelines.iter().enumerate() {
        assert!(!pipeline.layout.bindings.iter().any(|&(_, binding)| matches!(binding,
            crate::ShaderBinding::TextureArray { .. } | crate::ShaderBinding::BufferArray { .. }
        )), "fixed shaders cannot contain binding array layouts");
        for (stage_index, (name, stage)) in [
            (pipeline.vertex, naga::ShaderStage::Vertex),
            (pipeline.fragment, naga::ShaderStage::Fragment),
        ].into_iter().enumerate() {
            assert!(covered.insert(name), "duplicate fixed entry point {name}");
            let ep_index = module.entry_points.iter().position(|ep| ep.name == name)
                .unwrap_or_else(|| panic!("entry point {name} is missing"));
            let ep = &module.entry_points[ep_index];
            assert_eq!(ep.stage, stage, "entry point {name} has the wrong stage");
            if stage == naga::ShaderStage::Vertex {
                assert!(ep.function.arguments.iter().all(|arg| arg.binding.is_some()),
                    "fixed vertex entry points cannot require vertex fetch layouts");
            }
            for (device_class, module_info) in infos.iter().enumerate() {
                let ep_info = module_info.get_entry_point(ep_index);
                let (resolved_module, resolved_info) = naga::back::pipeline_constants::process_overrides(
                    &module, module_info, &crate::PipelineConstants::default(),
                ).unwrap();
                let mut resolved_module = resolved_module.into_owned();
                let mut group_infos = [pipeline.layout.to_info()];
                Shader::fill_resource_bindings(
                    &mut resolved_module, &mut group_infos, stage, ep_info, &[&pipeline.layout],
                );
                let mappings = Shader::fill_vertex_locations(&mut resolved_module, ep_index, &[]);
                assert!(mappings.is_empty());
                if device_class == 0 {
                    // These shaders validate without ray-query/nonuniform-array
                    // capabilities. The original baseline SPIR-V 1.3 works on
                    // both device classes; emitting 1.4 would duplicate code.
                    // https://docs.vulkan.org/guide/latest/versions.html#spir-v
                    let options = crate::spirv::options(
                        false, spv::WriterFlags::FORCE_POINT_SIZE, &[&pipeline.layout],
                    );
                    let pipeline_options = spv::PipelineOptions {
                        shader_stage: stage,
                        entry_point: name.to_owned(),
                    };
                    let mut words = spv::write_vec(
                        &resolved_module, &resolved_info, &options, Some(&pipeline_options),
                    ).unwrap();
                    discourage_loop_unrolling(&mut words);
                    writeln!(output, "static SPV_{pipeline_index}_{stage_index}: &[u32] = &[")?;
                    for chunk in words.chunks(8) {
                        for word in chunk { write!(output, "0x{word:08x},")?; }
                        writeln!(output)?;
                    }
                    writeln!(output, "];")?;
                }
                // Metadata is taken from the exact same transformations as the
                // emitted words; verify device classes cannot alter reflection.
                if device_class == 0 {
                    writeln!(output, "static ACCESS_{pipeline_index}_{stage_index}: &[::blade_graphics::StorageAccess] = &[")?;
                    for access in group_infos[0].binding_access.iter() {
                        writeln!(output, "::blade_graphics::StorageAccess::from_bits_retain({}),", access.bits())?;
                    }
                    writeln!(output, "];")?;
                } else {
                    let mut expected = [pipeline.layout.to_info()];
                    let mut comparison_module = module.clone();
                    Shader::fill_resource_bindings(&mut comparison_module, &mut expected,
                        stage, infos[0].get_entry_point(ep_index), &[&pipeline.layout]);
                    assert_eq!(group_infos[0].visibility, expected[0].visibility);
                    assert_eq!(group_infos[0].binding_access, expected[0].binding_access);
                }
            }
        }
        writeln!(output, "static BINDINGS_{pipeline_index}: &[(&str, ::blade_graphics::ShaderBinding)] = &[")?;
        for (name, binding) in &pipeline.layout.bindings {
            writeln!(output, "({name:?}, ::blade_graphics::ShaderBinding::{binding:?}),")?;
        }
        writeln!(output, "];")?;
    }
    assert_eq!(covered.len(), module.entry_points.len(),
        "all WGSL entry points must have a fixed pipeline/layout specialization");
    assert!(module.entry_points.iter().all(|ep| covered.contains(ep.name.as_str())));
    writeln!(output, "::blade_graphics::PrecompiledShader {{")?;
    writeln!(output, "validated_capabilities: [true, true], struct_sizes: &[")?;
    for (_, ty) in module.types.iter() {
        if let (Some(name), naga::TypeInner::Struct { span, .. }) = (&ty.name, &ty.inner) {
            writeln!(output, "({name:?}, {span}),")?;
        }
    }
    writeln!(output, "], entry_points: &[")?;
    for (pipeline_index, pipeline) in pipelines.iter().enumerate() {
        for (stage_index, (name, stage)) in [
            (pipeline.vertex, naga::ShaderStage::Vertex),
            (pipeline.fragment, naga::ShaderStage::Fragment),
        ].into_iter().enumerate() {
            let ep_index = module.entry_points.iter().position(|ep| ep.name == name).unwrap();
            let mut reflected = module.clone();
            let mut groups = [pipeline.layout.to_info()];
            Shader::fill_resource_bindings(&mut reflected, &mut groups, stage,
                infos[0].get_entry_point(ep_index), &[&pipeline.layout]);
            let stage_flag: crate::ShaderVisibility = stage.into();
            writeln!(output, "::blade_graphics::PrecompiledEntryPoint {{ name: {name:?},")?;
            writeln!(output, "stage: ::blade_graphics::ShaderVisibility::from_bits_retain({}),", stage_flag.bits())?;
            writeln!(output, "workgroup_size: {:?},", module.entry_points[ep_index].workgroup_size)?;
            writeln!(output, "visibility: ::blade_graphics::ShaderVisibility::from_bits_retain({}),", groups[0].visibility.bits())?;
            writeln!(output, "bindings: BINDINGS_{pipeline_index}, binding_access: ACCESS_{pipeline_index}_{stage_index},")?;
            writeln!(output, "spirv: SPV_{pipeline_index}_{stage_index}, }},")?;
        }
    }
    writeln!(output, "] }} }}")
}
