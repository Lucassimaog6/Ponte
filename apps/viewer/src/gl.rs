//! Renderizador OpenGL ES 3 do viewer.
//!
//! Dois caminhos para o mesmo shader NV12 → RGB (BT.709, faixa limitada):
//! - **dmabuf** (padrão): os planos Y/UV exportados pelo decoder viram
//!   `EGLImage`s e são ligados às texturas sem passar pela CPU;
//! - **cpu**: os planos chegam em memória e sobem com `glTexSubImage2D`.

#![allow(unsafe_code)]

use std::ffi::{CString, c_void};

use anyhow::{Context, anyhow, bail};
use glow::HasContext;
use ponte_codec::{DecodedFrame, DmaBufPlane};

const VERTEX: &str = r#"#version 300 es
out vec2 v_uv;
void main() {
    // Quad de tela cheia como triangle strip, sem buffers.
    vec2 p = vec2(float(gl_VertexID & 1), float((gl_VertexID >> 1) & 1));
    v_uv = vec2(p.x, 1.0 - p.y);
    gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
}
"#;

const FRAGMENT: &str = r#"#version 300 es
precision mediump float;
in vec2 v_uv;
uniform sampler2D t_y;
uniform sampler2D t_uv;
out vec4 color;
void main() {
    float y = (texture(t_y, v_uv).r - 16.0 / 255.0) * 1.164;
    vec2 c = texture(t_uv, v_uv).rg - 0.5;
    color = vec4(
        y + 1.793 * c.y,
        y - 0.213 * c.x - 0.533 * c.y,
        y + 2.112 * c.x,
        1.0);
}
"#;

// Constantes de EGL_EXT_image_dma_buf_import(_modifiers).
const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
const EGL_WIDTH: i32 = 0x3057;
const EGL_HEIGHT: i32 = 0x3056;
const EGL_LINUX_DRM_FOURCC_EXT: i32 = 0x3271;
const EGL_DMA_BUF_PLANE0_FD_EXT: i32 = 0x3272;
const EGL_DMA_BUF_PLANE0_OFFSET_EXT: i32 = 0x3273;
const EGL_DMA_BUF_PLANE0_PITCH_EXT: i32 = 0x3274;
const EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT: i32 = 0x3443;
const EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT: i32 = 0x3444;
const EGL_NONE: i32 = 0x3038;
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

type EglCreateImage =
    unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *mut c_void, *const i32) -> *mut c_void;
type EglDestroyImage = unsafe extern "C" fn(*mut c_void, *mut c_void) -> u32;
type GlEglImageTarget = unsafe extern "C" fn(u32, *mut c_void);

struct Egl {
    display: *mut c_void,
    create_image: EglCreateImage,
    destroy_image: EglDestroyImage,
    image_target: GlEglImageTarget,
}

impl Egl {
    fn load(video: &sdl3::VideoSubsystem) -> anyhow::Result<Self> {
        unsafe {
            let display = sdl3::sys::video::SDL_EGL_GetCurrentDisplay();
            if display.is_null() {
                bail!("contexto GL não usa EGL");
            }
            let egl = |name: &str| {
                let c = CString::new(name).expect("nome sem NUL");
                sdl3::sys::video::SDL_EGL_GetProcAddress(c.as_ptr())
                    .ok_or_else(|| anyhow!("{name} indisponível"))
            };
            let gl =
                |name: &str| video.gl_get_proc_address(name).ok_or_else(|| anyhow!("{name} indisponível"));
            Ok(Self {
                display: display.cast(),
                create_image: std::mem::transmute::<unsafe extern "C" fn(), EglCreateImage>(egl(
                    "eglCreateImageKHR",
                )?),
                destroy_image: std::mem::transmute::<unsafe extern "C" fn(), EglDestroyImage>(egl(
                    "eglDestroyImageKHR",
                )?),
                image_target: std::mem::transmute::<unsafe extern "C" fn(), GlEglImageTarget>(gl(
                    "glEGLImageTargetTexture2DOES",
                )?),
            })
        }
    }

    fn import(&self, p: &DmaBufPlane) -> anyhow::Result<*mut c_void> {
        let mut attrs = vec![
            EGL_WIDTH,
            p.width as i32,
            EGL_HEIGHT,
            p.height as i32,
            EGL_LINUX_DRM_FOURCC_EXT,
            p.fourcc as i32,
            EGL_DMA_BUF_PLANE0_FD_EXT,
            p.fd,
            EGL_DMA_BUF_PLANE0_OFFSET_EXT,
            p.offset as i32,
            EGL_DMA_BUF_PLANE0_PITCH_EXT,
            p.pitch as i32,
        ];
        if p.modifier != DRM_FORMAT_MOD_INVALID {
            attrs.extend([
                EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT,
                (p.modifier & 0xffff_ffff) as u32 as i32,
                EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT,
                (p.modifier >> 32) as u32 as i32,
            ]);
        }
        attrs.push(EGL_NONE);
        let image = unsafe {
            (self.create_image)(
                self.display,
                std::ptr::null_mut(),
                EGL_LINUX_DMA_BUF_EXT,
                std::ptr::null_mut(),
                attrs.as_ptr(),
            )
        };
        if image.is_null() {
            bail!("eglCreateImageKHR falhou para o plano {p:?}");
        }
        Ok(image)
    }
}

pub struct Renderer {
    gl: glow::Context,
    program: glow::Program,
    vao: glow::VertexArray,
    tex_y: glow::Texture,
    tex_uv: glow::Texture,
    egl: Option<Egl>,
    /// Tamanho alocado das texturas no caminho CPU.
    cpu_size: (u32, u32),
}

impl Renderer {
    pub fn new(video: &sdl3::VideoSubsystem, want_dmabuf: bool) -> anyhow::Result<Self> {
        unsafe {
            let gl = glow::Context::from_loader_function(|name| {
                video.gl_get_proc_address(name).map_or(std::ptr::null(), |f| f as *const c_void)
            });
            let program = gl.create_program().map_err(|e| anyhow!(e))?;
            for (kind, src) in [(glow::VERTEX_SHADER, VERTEX), (glow::FRAGMENT_SHADER, FRAGMENT)] {
                let shader = gl.create_shader(kind).map_err(|e| anyhow!(e))?;
                gl.shader_source(shader, src);
                gl.compile_shader(shader);
                if !gl.get_shader_compile_status(shader) {
                    bail!("shader: {}", gl.get_shader_info_log(shader));
                }
                gl.attach_shader(program, shader);
            }
            gl.link_program(program);
            if !gl.get_program_link_status(program) {
                bail!("link: {}", gl.get_program_info_log(program));
            }
            gl.use_program(Some(program));
            gl.uniform_1_i32(gl.get_uniform_location(program, "t_y").as_ref(), 0);
            gl.uniform_1_i32(gl.get_uniform_location(program, "t_uv").as_ref(), 1);
            let vao = gl.create_vertex_array().map_err(|e| anyhow!(e))?;
            gl.bind_vertex_array(Some(vao));

            let texture = || -> anyhow::Result<glow::Texture> {
                let t = gl.create_texture().map_err(|e| anyhow!(e))?;
                gl.bind_texture(glow::TEXTURE_2D, Some(t));
                for (p, v) in [
                    (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
                    (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                    (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                    (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
                ] {
                    gl.tex_parameter_i32(glow::TEXTURE_2D, p, v as i32);
                }
                Ok(t)
            };
            let (tex_y, tex_uv) = (texture()?, texture()?);

            let egl = if want_dmabuf {
                match Egl::load(video) {
                    Ok(e) => Some(e),
                    Err(e) => {
                        tracing::warn!(error = %e, "importação dmabuf indisponível; usando cópia na CPU");
                        None
                    }
                }
            } else {
                None
            };
            Ok(Self { gl, program, vao, tex_y, tex_uv, egl, cpu_size: (0, 0) })
        }
    }

    pub fn uses_dmabuf(&self) -> bool {
        self.egl.is_some()
    }

    /// Desenha o frame com letterbox numa área de `out_w × out_h` pixels.
    pub fn draw(&mut self, frame: &DecodedFrame, out_w: u32, out_h: u32) -> anyhow::Result<()> {
        let gl = &self.gl;
        unsafe {
            gl.viewport(0, 0, out_w as i32, out_h as i32);
            gl.clear_color(0.0, 0.0, 0.0, 1.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
            let (x, y, w, h) = letterbox(frame.width, frame.height, out_w, out_h);
            gl.viewport(x, y, w, h);
            gl.use_program(Some(self.program));
            gl.bind_vertex_array(Some(self.vao));
        }

        let mut images = Vec::new();
        if let (Some(egl), Some(planes)) = (&self.egl, frame.dmabuf_planes()) {
            for (unit, (tex, plane)) in
                [(self.tex_y, planes[0]), (self.tex_uv, planes[1])].into_iter().enumerate()
            {
                let image = match egl.import(&plane) {
                    Ok(i) => i,
                    Err(e) => {
                        for image in images {
                            unsafe { (egl.destroy_image)(egl.display, image) };
                        }
                        return Err(e);
                    }
                };
                images.push(image);
                unsafe {
                    gl.active_texture(glow::TEXTURE0 + unit as u32);
                    gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                    (egl.image_target)(glow::TEXTURE_2D, image);
                }
            }
            // O conteúdo da textura passa a ser cópia "virtual" do dmabuf; o
            // contexto de upload CPU precisa realocar se voltar a ser usado.
            self.cpu_size = (0, 0);
        } else {
            self.upload_cpu(frame).context("upload NV12")?;
        }

        unsafe {
            self.gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            if let Some(egl) = &self.egl {
                // As texturas mantêm o conteúdo; a EGLImage pode ir embora.
                for image in images {
                    (egl.destroy_image)(egl.display, image);
                }
            }
        }
        Ok(())
    }

    fn upload_cpu(&mut self, frame: &DecodedFrame) -> anyhow::Result<()> {
        let (Some((y, y_pitch)), Some((uv, uv_pitch))) = (frame.plane(0), frame.plane(1)) else {
            bail!("frame sem planos na CPU e sem importação dmabuf");
        };
        let gl = &self.gl;
        let (w, h) = (frame.width as i32, frame.height as i32);
        let (cw, ch) = ((w + 1) / 2, (h + 1) / 2);
        let realloc = self.cpu_size != (frame.width, frame.height);
        unsafe {
            for (unit, tex, internal, fmt, tw, th, data, row) in [
                (0, self.tex_y, glow::R8, glow::RED, w, h, y, y_pitch as i32),
                (1, self.tex_uv, glow::RG8, glow::RG, cw, ch, uv, uv_pitch as i32 / 2),
            ] {
                gl.active_texture(glow::TEXTURE0 + unit);
                gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, row);
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
                if realloc {
                    gl.tex_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        internal as i32,
                        tw,
                        th,
                        0,
                        fmt,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(None),
                    );
                }
                gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    0,
                    0,
                    tw,
                    th,
                    fmt,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(data)),
                );
            }
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
        }
        self.cpu_size = (frame.width, frame.height);
        Ok(())
    }
}

/// Retângulo (x, y, w, h) que encaixa o vídeo mantendo a proporção.
pub fn letterbox(w: u32, h: u32, ow: u32, oh: u32) -> (i32, i32, i32, i32) {
    let scale = (ow as f32 / w as f32).min(oh as f32 / h as f32);
    let (dw, dh) = ((w as f32 * scale).round() as i32, (h as f32 * scale).round() as i32);
    ((ow as i32 - dw) / 2, (oh as i32 - dh) / 2, dw, dh)
}

#[cfg(test)]
mod tests {
    use super::letterbox;

    #[test]
    fn letterbox_keeps_aspect() {
        assert_eq!(letterbox(1920, 1080, 1280, 720), (0, 0, 1280, 720));
        assert_eq!(letterbox(1920, 1080, 1280, 1024), (0, 152, 1280, 720));
        assert_eq!(letterbox(1080, 1920, 1280, 720), (437, 0, 405, 720));
    }
}
