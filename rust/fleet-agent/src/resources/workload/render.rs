//! Bounded offscreen fill-rate measurement. No display, software fallback or GPU settings.
use anyhow::{ensure, Context, Result};
use glow::HasContext;
use khronos_egl as egl;

pub struct Renderer {
    pub name: String,
    egl: egl::DynamicInstance<egl::EGL1_5>,
    display: egl::Display,
    surface: egl::Surface,
    context: egl::Context,
    gl: glow::Context,
    phase: glow::UniformLocation,
}

impl Renderer {
    pub fn new() -> Result<Self> {
        // SAFETY: all EGL and GLES operations are confined to the benchmark thread,
        // with a current context and a live loader until teardown.
        unsafe {
            let egl = egl::DynamicInstance::<egl::EGL1_5>::load_required()?;
            const SURFACELESS_MESA: u32 = 0x31dd;
            let display = egl.get_platform_display(
                SURFACELESS_MESA,
                egl::DEFAULT_DISPLAY,
                &[egl::ATTRIB_NONE],
            )?;
            egl.initialize(display)?;
            egl.bind_api(egl::OPENGL_ES_API)?;
            let config = egl
                .choose_first_config(
                    display,
                    &[
                        egl::SURFACE_TYPE,
                        egl::PBUFFER_BIT,
                        egl::RENDERABLE_TYPE,
                        egl::OPENGL_ES3_BIT,
                        egl::RED_SIZE,
                        8,
                        egl::NONE,
                    ],
                )?
                .context("No offscreen GLES 3 surface")?;
            let surface = egl.create_pbuffer_surface(
                display,
                config,
                &[egl::WIDTH, 1280, egl::HEIGHT, 720, egl::NONE],
            )?;
            let context = egl.create_context(
                display,
                config,
                None,
                &[egl::CONTEXT_CLIENT_VERSION, 3, egl::NONE],
            )?;
            egl.make_current(display, Some(surface), Some(surface), Some(context))?;
            let gl = glow::Context::from_loader_function(|name| {
                egl.get_proc_address(name)
                    .map_or(std::ptr::null(), |f| f as *const _)
            });
            let name = gl.get_parameter_string(glow::RENDERER);
            ensure!(
                !["llvmpipe", "softpipe", "swrast", "swiftshader", "software"]
                    .iter()
                    .any(|s| name.to_lowercase().contains(s)),
                "No hardware renderer: {name}"
            );
            let program = gl.create_program().map_err(anyhow::Error::msg)?;
            for (kind,source) in [
                (glow::VERTEX_SHADER,"#version 300 es\nvoid main(){vec2 p=vec2((gl_VertexID<<1)&2,gl_VertexID&2);gl_Position=vec4(p*2.0-1.0,0.0,1.0);}"),
                (glow::FRAGMENT_SHADER,"#version 300 es\nprecision highp float; uniform float phase; out vec4 color; void main(){vec2 p=gl_FragCoord.xy/720.0; color=vec4(sin(p.x+phase),cos(p.y+phase),p.x*p.y,1.0);}"),
            ] {
                let shader=gl.create_shader(kind).map_err(anyhow::Error::msg)?;
                gl.shader_source(shader,source);
                gl.compile_shader(shader);
                ensure!(gl.get_shader_compile_status(shader),"{}",gl.get_shader_info_log(shader));
                gl.attach_shader(program,shader);
                gl.delete_shader(shader);
            }
            gl.link_program(program);
            ensure!(
                gl.get_program_link_status(program),
                "{}",
                gl.get_program_info_log(program)
            );
            gl.use_program(Some(program));
            let phase = gl
                .get_uniform_location(program, "phase")
                .context("Missing frame uniform")?;
            gl.delete_program(program);
            Ok(Self {
                name,
                egl,
                display,
                surface,
                context,
                gl,
                phase,
            })
        }
    }
    pub fn frame(&self, index: u64) -> Result<()> {
        unsafe {
            self.gl
                .uniform_1_f32(Some(&self.phase), index as f32 * 0.01);
            self.gl.draw_arrays(glow::TRIANGLES, 0, 3);
            self.gl.finish();
            ensure!(self.gl.get_error() == glow::NO_ERROR, "Render failed");
        }
        Ok(())
    }
}
impl Drop for Renderer {
    fn drop(&mut self) {
        let _ = self.egl.make_current(self.display, None, None, None);
        let _ = self.egl.destroy_context(self.display, self.context);
        let _ = self.egl.destroy_surface(self.display, self.surface);
        let _ = self.egl.terminate(self.display);
    }
}
