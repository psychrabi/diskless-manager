//! Reads display buffers back through the GPU that owns them.
//!
//! Graphics drivers store what they display in tiled or compressed layouts only
//! they understand. The image's own EGL/GLES driver is loaded at run time to
//! draw those buffers into a plain RGBA one.
//!
//! All unsafe code calls EGL/GLES through signatures from the Khronos headers.
//! Pointers passed to a call outlive it, and the context is used only on the
//! thread that created it: `Renderer` holds raw pointers, so it is not `Send`.

use super::capture::{Layer, Rect};
use anyhow::{ensure, Context, Result};
use drm::buffer::DrmModifier;
use libloading::Library;
use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::ptr::{null, null_mut};

const EGL_NONE: c_int = 0x3038;
const EGL_OPENGL_ES_API: c_uint = 0x30A0;
const EGL_CONTEXT_CLIENT_VERSION: c_int = 0x3098;
const EGL_PLATFORM_DEVICE_EXT: c_uint = 0x313F;
const EGL_DRM_DEVICE_FILE_EXT: c_int = 0x3233;
const EGL_LINUX_DMA_BUF_EXT: c_uint = 0x3270;
const EGL_HEIGHT: c_int = 0x3056;
const EGL_WIDTH: c_int = 0x3057;
const EGL_LINUX_DRM_FOURCC_EXT: c_int = 0x3271;
/// fd, offset, pitch, modifier low and modifier high attributes of each plane.
const EGL_PLANE_ATTRIBUTES: [[c_int; 5]; 4] = [
    [0x3272, 0x3273, 0x3274, 0x3443, 0x3444],
    [0x3275, 0x3276, 0x3277, 0x3445, 0x3446],
    [0x3278, 0x3279, 0x327A, 0x3447, 0x3448],
    [0x3440, 0x3441, 0x3442, 0x3449, 0x344A],
];

const GL_TEXTURE_2D: c_uint = 0x0DE1;
const GL_TEXTURE_EXTERNAL_OES: c_uint = 0x8D65;
const GL_RGBA: c_uint = 0x1908;
const GL_UNSIGNED_BYTE: c_uint = 0x1401;
const GL_FLOAT: c_uint = 0x1406;
const GL_FRAMEBUFFER: c_uint = 0x8D40;
const GL_COLOR_ATTACHMENT0: c_uint = 0x8CE0;
const GL_FRAMEBUFFER_COMPLETE: c_uint = 0x8CD5;
const GL_TEXTURE_MIN_FILTER: c_uint = 0x2801;
const GL_TEXTURE_MAG_FILTER: c_uint = 0x2800;
const GL_LINEAR: c_int = 0x2601;
const GL_BLEND: c_uint = 0x0BE2;
const GL_ONE: c_uint = 1;
const GL_ONE_MINUS_SRC_ALPHA: c_uint = 0x0303;
const GL_COLOR_BUFFER_BIT: c_uint = 0x4000;
const GL_TRIANGLE_STRIP: c_uint = 5;
const GL_VERTEX_SHADER: c_uint = 0x8B31;
const GL_FRAGMENT_SHADER: c_uint = 0x8B30;
const GL_LINK_STATUS: c_uint = 0x8B82;
const GL_RENDERER: c_uint = 0x1F01;

const VERTEX_SHADER: &CStr = c"attribute vec2 position; attribute vec2 source; varying vec2 at;
void main() { gl_Position = vec4(position, 0.0, 1.0); at = source; }";
const FRAGMENT_SHADER: &CStr = c"#extension GL_OES_EGL_image_external : require
precision highp float; varying vec2 at; uniform samplerExternalOES image;
void main() { gl_FragColor = texture2D(image, at); }";

type Handle = *mut c_void;

macro_rules! functions {
    ($($name:ident: $symbol:literal fn($($argument:ty),*) $(-> $result:ty)?;)*) => {
        struct Functions { $($name: unsafe extern "C" fn($($argument),*) $(-> $result)?,)* }

        impl Functions {
            fn load(find: unsafe extern "C" fn(*const c_char) -> Handle) -> Result<Self> {
                Ok(Self { $($name: {
                    // SAFETY: the name is NUL-terminated.
                    let address = unsafe { find($symbol.as_ptr()) };
                    ensure!(!address.is_null(), "the graphics driver has no {:?}", $symbol);
                    // SAFETY: the driver returned this address for exactly this function.
                    unsafe { std::mem::transmute::<Handle, unsafe extern "C" fn($($argument),*) $(-> $result)?>(address) }
                },)* })
            }
        }
    };
}

functions! {
    query_devices: c"eglQueryDevicesEXT" fn(c_int, *mut Handle, *mut c_int) -> c_uint;
    query_device_string: c"eglQueryDeviceStringEXT" fn(Handle, c_int) -> *const c_char;
    platform_display: c"eglGetPlatformDisplayEXT" fn(c_uint, Handle, *const c_int) -> Handle;
    initialize: c"eglInitialize" fn(Handle, *mut c_int, *mut c_int) -> c_uint;
    terminate: c"eglTerminate" fn(Handle) -> c_uint;
    bind_api: c"eglBindAPI" fn(c_uint) -> c_uint;
    create_context: c"eglCreateContext" fn(Handle, Handle, Handle, *const c_int) -> Handle;
    make_current: c"eglMakeCurrent" fn(Handle, Handle, Handle, Handle) -> c_uint;
    create_image: c"eglCreateImageKHR" fn(Handle, Handle, c_uint, Handle, *const c_int) -> Handle;
    destroy_image: c"eglDestroyImageKHR" fn(Handle, Handle) -> c_uint;
    image_target: c"glEGLImageTargetTexture2DOES" fn(c_uint, Handle);
    get_error: c"glGetError" fn() -> c_uint;
    get_string: c"glGetString" fn(c_uint) -> *const c_char;
    gen_textures: c"glGenTextures" fn(c_int, *mut c_uint);
    delete_textures: c"glDeleteTextures" fn(c_int, *const c_uint);
    bind_texture: c"glBindTexture" fn(c_uint, c_uint);
    tex_parameter: c"glTexParameteri" fn(c_uint, c_uint, c_int);
    tex_image: c"glTexImage2D" fn(c_uint, c_int, c_int, c_int, c_int, c_int, c_uint, c_uint, *const c_void);
    gen_framebuffers: c"glGenFramebuffers" fn(c_int, *mut c_uint);
    bind_framebuffer: c"glBindFramebuffer" fn(c_uint, c_uint);
    framebuffer_texture: c"glFramebufferTexture2D" fn(c_uint, c_uint, c_uint, c_uint, c_int);
    framebuffer_status: c"glCheckFramebufferStatus" fn(c_uint) -> c_uint;
    create_shader: c"glCreateShader" fn(c_uint) -> c_uint;
    shader_source: c"glShaderSource" fn(c_uint, c_int, *const *const c_char, *const c_int);
    compile_shader: c"glCompileShader" fn(c_uint);
    create_program: c"glCreateProgram" fn() -> c_uint;
    attach_shader: c"glAttachShader" fn(c_uint, c_uint);
    bind_attribute: c"glBindAttribLocation" fn(c_uint, c_uint, *const c_char);
    link_program: c"glLinkProgram" fn(c_uint);
    program_status: c"glGetProgramiv" fn(c_uint, c_uint, *mut c_int);
    use_program: c"glUseProgram" fn(c_uint);
    enable_attribute: c"glEnableVertexAttribArray" fn(c_uint);
    attribute_pointer: c"glVertexAttribPointer" fn(c_uint, c_int, c_uint, u8, c_int, *const c_void);
    viewport: c"glViewport" fn(c_int, c_int, c_int, c_int);
    clear_color: c"glClearColor" fn(f32, f32, f32, f32);
    clear: c"glClear" fn(c_uint);
    enable: c"glEnable" fn(c_uint);
    disable: c"glDisable" fn(c_uint);
    blend: c"glBlendFunc" fn(c_uint, c_uint);
    draw: c"glDrawArrays" fn(c_uint, c_int, c_int);
    read_pixels: c"glReadPixels" fn(c_int, c_int, c_int, c_int, c_uint, c_uint, *mut c_void);
}

pub struct Renderer {
    gl: Functions,
    display: Handle,
    output: c_uint,
    size: (u32, u32),
    /// Keeps the driver loaded for as long as its functions are used.
    _library: Library,
}

impl Renderer {
    /// Open the driver of the GPU behind `card`, for example `/dev/dri/card0`.
    pub fn open(card: &Path) -> Result<Self> {
        // SAFETY: libEGL's initialisers have no requirements on the caller.
        let library = unsafe { Library::new("libEGL.so.1") }.context("EGL is not installed")?;
        // SAFETY: the signature is eglGetProcAddress's.
        let find = unsafe {
            *library.get::<unsafe extern "C" fn(*const c_char) -> Handle>(b"eglGetProcAddress\0")?
        };
        let gl = Functions::load(find)?;
        let display = display_for(&gl, card)?;
        let renderer = Self {
            gl,
            display,
            output: 0,
            size: (0, 0),
            _library: library,
        };
        renderer.set_up()?;
        Ok(renderer)
    }

    fn set_up(&self) -> Result<()> {
        let gl = &self.gl;
        // SAFETY: see the module documentation.
        unsafe {
            ensure!(
                (gl.bind_api)(EGL_OPENGL_ES_API) != 0,
                "OpenGL ES is missing"
            );
            let attributes = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
            let context =
                (gl.create_context)(self.display, null_mut(), null_mut(), attributes.as_ptr());
            ensure!(!context.is_null(), "could not create a graphics context");
            ensure!(
                (gl.make_current)(self.display, null_mut(), null_mut(), context) != 0,
                "could not use the graphics context"
            );
            // Without a driver for the GPU, Mesa draws on the CPU. That gains
            // nothing over reading the buffer directly, and it was seen to
            // crash on buffers a desktop had just released.
            let name = (gl.get_string)(GL_RENDERER);
            let name = if name.is_null() {
                String::new()
            } else {
                CStr::from_ptr(name).to_string_lossy().to_lowercase()
            };
            ensure!(
                !["llvmpipe", "softpipe", "swrast", "software"]
                    .iter()
                    .any(|software| name.contains(software)),
                "the image has no driver for this graphics card"
            );
            let program = (gl.create_program)();
            for (kind, source) in [
                (GL_VERTEX_SHADER, VERTEX_SHADER),
                (GL_FRAGMENT_SHADER, FRAGMENT_SHADER),
            ] {
                let shader = (gl.create_shader)(kind);
                (gl.shader_source)(shader, 1, &source.as_ptr(), null());
                (gl.compile_shader)(shader);
                (gl.attach_shader)(program, shader);
            }
            (gl.bind_attribute)(program, 0, c"position".as_ptr());
            (gl.bind_attribute)(program, 1, c"source".as_ptr());
            (gl.link_program)(program);
            let mut linked = 0;
            (gl.program_status)(program, GL_LINK_STATUS, &mut linked);
            ensure!(linked != 0, "the graphics driver refused the shaders");
            (gl.use_program)(program);
            (gl.enable_attribute)(0);
            (gl.enable_attribute)(1);
            let mut framebuffer = 0;
            (gl.gen_framebuffers)(1, &mut framebuffer);
            (gl.bind_framebuffer)(GL_FRAMEBUFFER, framebuffer);
            (gl.blend)(GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
        }
        Ok(())
    }

    fn resize(&mut self, size: (u32, u32)) -> Result<()> {
        if self.size == size {
            return Ok(());
        }
        let gl = &self.gl;
        // SAFETY: see the module documentation. A null image allocates storage.
        unsafe {
            (gl.delete_textures)(1, &self.output);
            (gl.gen_textures)(1, &mut self.output);
            (gl.bind_texture)(GL_TEXTURE_2D, self.output);
            (gl.tex_image)(
                GL_TEXTURE_2D,
                0,
                GL_RGBA as c_int,
                size.0 as c_int,
                size.1 as c_int,
                0,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                null(),
            );
            (gl.framebuffer_texture)(
                GL_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                self.output,
                0,
            );
            ensure!(
                (gl.framebuffer_status)(GL_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE,
                "the graphics driver cannot draw a {}x{} picture",
                size.0,
                size.1
            );
            (gl.viewport)(0, 0, size.0 as c_int, size.1 as c_int);
        }
        self.size = size;
        Ok(())
    }

    /// Draw `layers` bottom to top and return the picture as RGBA rows.
    pub fn compose(&mut self, size: (u32, u32), layers: &[Layer]) -> Result<Vec<u8>> {
        self.resize(size)?;
        let gl = &self.gl;
        // SAFETY: see the module documentation.
        unsafe {
            (gl.clear_color)(0.0, 0.0, 0.0, 1.0);
            (gl.clear)(GL_COLOR_BUFFER_BIT);
        }
        let mut drawn = Vec::new();
        let result = layers
            .iter()
            .enumerate()
            .try_for_each(|(index, layer)| {
                drawn.push(self.draw(size, layer, index > 0)?);
                Ok(())
            })
            .and_then(|()| self.read(size));
        // Drawing may happen as late as the read, so buffers go after it.
        for (texture, image) in drawn {
            // SAFETY: both were created by `draw` and are not used again.
            unsafe {
                (self.gl.delete_textures)(1, &texture);
                (self.gl.destroy_image)(self.display, image);
            }
        }
        result
    }

    fn read(&self, size: (u32, u32)) -> Result<Vec<u8>> {
        let gl = &self.gl;
        let mut pixels = vec![0u8; size.0 as usize * size.1 as usize * 4];
        // SAFETY: `pixels` holds exactly width * height RGBA values, and rows of
        // four-byte pixels always meet the default pack alignment of four.
        let error = unsafe {
            (gl.read_pixels)(
                0,
                0,
                size.0 as c_int,
                size.1 as c_int,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                pixels.as_mut_ptr().cast(),
            );
            (gl.get_error)()
        };
        ensure!(error == 0, "the graphics driver reported error {error:#x}");
        Ok(pixels)
    }

    /// Draw one layer and return its texture and image, for the caller to free.
    fn draw(&self, size: (u32, u32), layer: &Layer, blend: bool) -> Result<(c_uint, Handle)> {
        let gl = &self.gl;
        let attributes = image_attributes(layer);
        let vertices = quad(size, layer);
        // SAFETY: see the module documentation. `vertices` outlives the draw
        // call that reads it, and the driver duplicates the descriptors.
        unsafe {
            let image = (gl.create_image)(
                self.display,
                null_mut(),
                EGL_LINUX_DMA_BUF_EXT,
                null_mut(),
                attributes.as_ptr(),
            );
            ensure!(
                !image.is_null(),
                "the graphics driver refused the display buffer"
            );
            let mut texture = 0;
            (gl.gen_textures)(1, &mut texture);
            (gl.bind_texture)(GL_TEXTURE_EXTERNAL_OES, texture);
            for filter in [GL_TEXTURE_MIN_FILTER, GL_TEXTURE_MAG_FILTER] {
                (gl.tex_parameter)(GL_TEXTURE_EXTERNAL_OES, filter, GL_LINEAR);
            }
            (gl.image_target)(GL_TEXTURE_EXTERNAL_OES, image);
            if blend {
                (gl.enable)(GL_BLEND);
            } else {
                (gl.disable)(GL_BLEND);
            }
            let stride = 4 * size_of::<f32>() as c_int;
            (gl.attribute_pointer)(0, 2, GL_FLOAT, 0, stride, vertices.as_ptr().cast());
            (gl.attribute_pointer)(1, 2, GL_FLOAT, 0, stride, vertices[2..].as_ptr().cast());
            (gl.draw)(GL_TRIANGLE_STRIP, 0, 4);
            Ok((texture, image))
        }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        // SAFETY: nothing uses the display after this; releasing the context
        // first lets the driver free it.
        unsafe {
            (self.gl.make_current)(self.display, null_mut(), null_mut(), null_mut());
            (self.gl.terminate)(self.display);
        }
    }
}

fn display_for(gl: &Functions, card: &Path) -> Result<Handle> {
    let card = CString::new(card.as_os_str().as_encoded_bytes())?;
    let mut devices = [null_mut(); 16];
    let mut count = 0;
    // SAFETY: the driver writes at most `devices.len()` handles.
    unsafe {
        ensure!(
            (gl.query_devices)(devices.len() as c_int, devices.as_mut_ptr(), &mut count) != 0,
            "could not list graphics devices"
        );
        for device in devices.iter().take(count as usize) {
            let file = (gl.query_device_string)(*device, EGL_DRM_DEVICE_FILE_EXT);
            if file.is_null() || CStr::from_ptr(file) != card.as_c_str() {
                continue;
            }
            let display = (gl.platform_display)(EGL_PLATFORM_DEVICE_EXT, *device, null());
            ensure!(
                !display.is_null() && (gl.initialize)(display, null_mut(), null_mut()) != 0,
                "could not start the graphics driver of {card:?}"
            );
            return Ok(display);
        }
    }
    anyhow::bail!("no graphics driver handles {card:?}")
}

fn image_attributes(layer: &Layer) -> Vec<c_int> {
    let mut attributes = vec![
        EGL_WIDTH,
        layer.size.0 as c_int,
        EGL_HEIGHT,
        layer.size.1 as c_int,
        EGL_LINUX_DRM_FOURCC_EXT,
        layer.format as u32 as c_int,
    ];
    // A driver that does not report a modifier knows the layout itself.
    let modifier = layer
        .modifier
        .filter(|modifier| *modifier != DrmModifier::Invalid)
        .map(u64::from);
    for (plane, names) in layer.planes.iter().zip(EGL_PLANE_ATTRIBUTES) {
        attributes.extend([
            names[0],
            plane.file.as_raw_fd(),
            names[1],
            plane.offset as c_int,
            names[2],
            plane.pitch as c_int,
        ]);
        if let Some(modifier) = modifier {
            attributes.extend([
                names[3],
                modifier as u32 as c_int,
                names[4],
                (modifier >> 32) as u32 as c_int,
            ]);
        }
    }
    attributes.push(EGL_NONE);
    attributes
}

/// Position and source coordinates of a triangle strip. Row 0 of the picture is
/// GL's first row, so the read-back needs no flip.
fn quad(size: (u32, u32), layer: &Layer) -> [f32; 16] {
    let corner = |rect: &Rect, right: bool, bottom: bool| {
        (
            rect.x + if right { rect.width } else { 0.0 },
            rect.y + if bottom { rect.height } else { 0.0 },
        )
    };
    let mut vertices = [0.0; 16];
    for (vertex, (right, bottom)) in vertices.as_chunks_mut::<4>().0.iter_mut().zip([
        (false, false),
        (true, false),
        (false, true),
        (true, true),
    ]) {
        let (x, y) = corner(&layer.target, right, bottom);
        let (u, v) = corner(&layer.source, right, bottom);
        vertex.copy_from_slice(&[
            x / size.0 as f32 * 2.0 - 1.0,
            y / size.1 as f32 * 2.0 - 1.0,
            u / layer.size.0 as f32,
            v / layer.size.1 as f32,
        ]);
    }
    vertices
}

#[cfg(test)]
mod tests {
    use super::super::capture::BufferPlane;
    use super::*;
    use drm::buffer::DrmFourcc;
    use std::fs::OpenOptions;
    use std::os::fd::{FromRawFd, OwnedFd};

    const SIZE: (u32, u32) = (300, 200);

    fn pixel(x: u32, y: u32) -> [u8; 4] {
        [x as u8, y as u8, (x / 256 * 100) as u8, 255]
    }

    /// Opt-in: let the GPU store a picture in the layout it picks for a screen
    /// and check that it is read back unchanged. Shows nothing on the screen.
    #[test]
    #[ignore = "needs a graphics card in DISKLESS_CLIENT_TEST_CARD, for example /dev/dri/card0"]
    fn a_tiled_buffer_is_read_back_unchanged() {
        const WRITE: c_uint = 2;
        const SCANOUT_AND_RENDERING: c_uint = 1 | 4;
        let card = std::env::var("DISKLESS_CLIENT_TEST_CARD").unwrap();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&card)
            .unwrap();
        // SAFETY: signatures from gbm.h. The device and buffer live until the
        // process ends, and the mapping is written within its stride.
        let layer = unsafe {
            let gbm = Box::leak(Box::new(Library::new("libgbm.so.1").unwrap()));
            macro_rules! gbm {
                ($name:literal, fn($($argument:ty),*) -> $result:ty) => {
                    *gbm.get::<unsafe extern "C" fn($($argument),*) -> $result>($name).unwrap()
                };
            }
            let device = gbm!(b"gbm_create_device\0", fn(c_int) -> Handle)(file.as_raw_fd());
            assert!(!device.is_null());
            let create = gbm!(b"gbm_bo_create\0", fn(Handle, u32, u32, u32, u32) -> Handle);
            let format = DrmFourcc::Xrgb8888;
            let buffer = create(device, SIZE.0, SIZE.1, format as u32, SCANOUT_AND_RENDERING);
            assert!(!buffer.is_null());
            let (mut stride, mut mapping) = (0u32, null_mut());
            let map = gbm!(
                b"gbm_bo_map\0",
                fn(Handle, u32, u32, u32, u32, u32, *mut u32, *mut Handle) -> Handle
            );
            let address = map(
                buffer,
                0,
                0,
                SIZE.0,
                SIZE.1,
                WRITE,
                &mut stride,
                &mut mapping,
            );
            assert!(!address.is_null());
            for y in 0..SIZE.1 {
                let row = address.cast::<u8>().add((y * stride) as usize);
                for x in 0..SIZE.0 {
                    let [r, g, b, _] = pixel(x, y);
                    row.add(x as usize * 4)
                        .cast::<[u8; 4]>()
                        .write([b, g, r, 0]);
                }
            }
            gbm!(b"gbm_bo_unmap\0", fn(Handle, Handle) -> ())(buffer, mapping);
            let modifier = gbm!(b"gbm_bo_get_modifier\0", fn(Handle) -> u64)(buffer);
            let count = gbm!(b"gbm_bo_get_plane_count\0", fn(Handle) -> c_int)(buffer);
            eprintln!("modifier {modifier:#x}, {count} plane(s)");
            assert_ne!(
                modifier, 0,
                "the GPU picked a plain layout, which proves nothing"
            );
            let planes = (0..count)
                .map(|plane| BufferPlane {
                    file: OwnedFd::from_raw_fd(gbm!(
                        b"gbm_bo_get_fd_for_plane\0",
                        fn(Handle, c_int) -> c_int
                    )(buffer, plane)),
                    offset: gbm!(b"gbm_bo_get_offset\0", fn(Handle, c_int) -> u32)(buffer, plane),
                    pitch: gbm!(b"gbm_bo_get_stride_for_plane\0", fn(Handle, c_int) -> u32)(
                        buffer, plane,
                    ),
                })
                .collect();
            let full = Rect {
                x: 0.0,
                y: 0.0,
                width: SIZE.0 as f32,
                height: SIZE.1 as f32,
            };
            Layer {
                size: SIZE,
                format,
                modifier: Some(modifier.into()),
                planes,
                source: full,
                target: full,
            }
        };
        let mut renderer = Renderer::open(Path::new(&card)).unwrap();
        for _ in 0..2 {
            let picture = renderer
                .compose(SIZE, std::slice::from_ref(&layer))
                .unwrap();
            for y in 0..SIZE.1 {
                for x in 0..SIZE.0 {
                    let at = ((y * SIZE.0 + x) * 4) as usize;
                    assert_eq!(picture[at..at + 4], pixel(x, y), "at {x},{y}");
                }
            }
        }
    }
}
