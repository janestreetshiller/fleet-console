// Shared by the published dynamic Vulkan path and the fixed shader generator.
// Keep device/layout writer policy in one place, independent of GPU creation.
use naga::back::spv;

pub(crate) fn options(
    ray_tracing: bool,
    flags: spv::WriterFlags,
    data_layouts: &[&crate::ShaderDataLayout],
) -> spv::Options<'static> {
    let mut binding_map = spv::BindingMap::default();
    for (group_index, layout) in data_layouts.iter().enumerate() {
        for (binding_index, &(_, binding)) in layout.bindings.iter().enumerate() {
            match binding {
                crate::ShaderBinding::TextureArray { count }
                | crate::ShaderBinding::BufferArray { count } => {
                    binding_map.insert(
                        naga::ResourceBinding {
                            group: group_index as u32,
                            binding: binding_index as u32,
                        },
                        spv::BindingInfo { binding_array_size: Some(count) },
                    );
                }
                _ => {}
            }
        }
    }
    spv::Options {
        lang_version: if ray_tracing { (1, 4) } else { (1, 3) },
        flags,
        binding_map,
        capabilities: None,
        bounds_check_policies: naga::proc::BoundsCheckPolicies::default(),
        zero_initialize_workgroup_memory: spv::ZeroInitializeWorkgroupMemoryMode::None,
        force_loop_bounding: false,
        debug_info: None,
    }
}
