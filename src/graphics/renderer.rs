//! Frame recording structures and the wgpu backend that executes them.
//!
//! Draw calls made through [`Graphics`](super::Graphics) never touch the GPU
//! directly. Sprites, glyphs and shapes are appended to one CPU array of
//! [`QuadInstance`]s (48 bytes each, expanded to corners by the vertex shader)
//! and consecutive draws sharing a texture + state are merged into a single
//! [`DrawCmd`]. Only user meshes use a classic vertex/index buffer. At the end
//! of the frame everything is uploaded through one reused buffer ([`Staging`])
//! and replayed in as few render passes as possible.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc;

use super::Color;
use super::image::{Gpu, IMAGE_FORMAT, Image};
use super::shader::{DEFAULT_EFFECT, PRELUDE, ShaderInner};
use crate::util::FxBuild;

/// A vertex as consumed by the built-in shaders. Positions are in the current
/// target's coordinate space (logical pixels for the screen).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Vertex {
    /// Position in pixels, before the current transform.
    pub pos: [f32; 2],
    /// Texture coordinate in `0..1`.
    pub uv: [f32; 2],
    /// RGBA8 vertex color.
    pub color: [u8; 4],
}

impl Vertex {
    /// A vertex at `(x, y)` with texture coordinate `(u, v)`. Use
    /// [`Color::to_rgba8`](super::Color::to_rgba8) for `color`.
    pub const fn new(x: f32, y: f32, u: f32, v: f32, color: [u8; 4]) -> Self {
        Vertex {
            pos: [x, y],
            uv: [u, v],
            color,
        }
    }
}

/// How drawn pixels are combined with what is already on the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BlendMode {
    /// Standard alpha blending.
    #[default]
    Alpha,
    /// Alpha blending for sources whose color is already multiplied by alpha
    /// (e.g. canvases that were drawn into with `Alpha`).
    PremultipliedAlpha,
    /// Additive: great for glows, lasers and particles.
    Add,
    /// Subtracts the source from the destination.
    Subtract,
    /// Multiplies source and destination.
    Multiply,
    /// Overwrites the destination, including alpha.
    Replace,
    /// Inverse multiply; brightens.
    Screen,
    /// Keeps the brighter of source and destination.
    Lighten,
    /// Keeps the darker of source and destination.
    Darken,
}

impl BlendMode {
    fn to_wgpu(self) -> Option<wgpu::BlendState> {
        use wgpu::{BlendComponent as C, BlendFactor as F, BlendOperation as O};
        let c = |src, dst, op| C {
            src_factor: src,
            dst_factor: dst,
            operation: op,
        };
        let state = |color, alpha| Some(wgpu::BlendState { color, alpha });
        match self {
            BlendMode::Alpha => state(
                c(F::SrcAlpha, F::OneMinusSrcAlpha, O::Add),
                c(F::One, F::OneMinusSrcAlpha, O::Add),
            ),
            BlendMode::PremultipliedAlpha => state(
                c(F::One, F::OneMinusSrcAlpha, O::Add),
                c(F::One, F::OneMinusSrcAlpha, O::Add),
            ),
            BlendMode::Add => state(c(F::SrcAlpha, F::One, O::Add), c(F::Zero, F::One, O::Add)),
            BlendMode::Subtract => state(
                c(F::SrcAlpha, F::One, O::ReverseSubtract),
                c(F::Zero, F::One, O::ReverseSubtract),
            ),
            BlendMode::Multiply => {
                state(c(F::Dst, F::Zero, O::Add), c(F::DstAlpha, F::Zero, O::Add))
            }
            BlendMode::Replace => None,
            BlendMode::Screen => state(
                c(F::One, F::OneMinusSrc, O::Add),
                c(F::One, F::OneMinusSrcAlpha, O::Add),
            ),
            BlendMode::Lighten => state(c(F::One, F::One, O::Max), c(F::One, F::One, O::Max)),
            BlendMode::Darken => state(c(F::One, F::One, O::Min), c(F::One, F::One, O::Min)),
        }
    }
}

/// One textured quad (or, with `kind == SOLID_KIND`, any four-cornered piece of a
/// shape) of immediate-mode geometry. The vertex shader expands it into its
/// corners, so a sprite costs 48 bytes of upload instead of four vertices plus six
/// indices (104 bytes).
///
/// For a textured quad, `p0`, `p1` and `p2` are the corners at uv `(u0, v0)`,
/// `(u1, v0)` and `(u0, v1)`; the fourth corner is `p1 + p2 - p0` (an affine
/// transform of a rectangle is always a parallelogram). A solid one samples a single
/// texel, at `(u0, v0)`, which leaves the other two numbers free to hold its fourth
/// corner. It's drawn as the triangles `p0 p1 p3` and `p0 p3 p2`, so it covers two
/// neighbouring triangles of a shape, or one if two corners are the same.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct QuadInstance {
    pub p0: [f32; 2],
    pub p1: [f32; 2],
    pub p2: [f32; 2],
    pub uv: [f32; 4],
    pub color: [u8; 4],
    pub kind: u32,
}

pub(crate) const QUAD_KIND: u32 = 0;
pub(crate) const SOLID_KIND: u32 = 1;
const INSTANCE_SIZE: u64 = std::mem::size_of::<QuadInstance>() as u64;

impl QuadInstance {
    /// The solid triangles `a b c` and `a c d`, sampling the texel at `uv`.
    #[inline(always)]
    pub fn solid(corners: [[f32; 2]; 4], uv: [f32; 2], color: [u8; 4]) -> Self {
        let [a, b, c, d] = corners;
        QuadInstance {
            p0: a,
            p1: b,
            p2: d,
            uv: [uv[0], uv[1], c[0], c[1]],
            color,
            kind: SOLID_KIND,
        }
    }
}

/// Which pipeline (vertex layout) a command uses.
#[derive(Debug, Hash, PartialEq, Eq, Clone, Copy)]
pub(crate) enum GeomKind {
    /// Instanced [`QuadInstance`]s.
    Quads,
    /// Indexed [`Vertex`] triangles (`Graphics::mesh`).
    Mesh,
}

pub(crate) enum Geometry {
    /// A range of this frame's shared quad instances.
    Quads,
    /// A range of this frame's shared mesh index buffer.
    Mesh,
    /// Quad instances retained in a buffer owned by a `SpriteBatch`.
    Retained { instances: Arc<wgpu::Buffer> },
}

impl Geometry {
    fn kind(&self) -> GeomKind {
        match self {
            Geometry::Mesh => GeomKind::Mesh,
            Geometry::Quads | Geometry::Retained { .. } => GeomKind::Quads,
        }
    }
}

pub(crate) struct DrawCmd {
    pub shader: Option<Arc<ShaderInner>>,
    pub blend: BlendMode,
    pub texture: Arc<wgpu::BindGroup>,
    /// Which [`Image`] `texture` belongs to.
    pub image: u64,
    pub geometry: Geometry,
    /// Range of quad instances (quads, sprite batches) or indices (meshes).
    pub start: u32,
    pub end: u32,
    /// Physical pixel scissor rectangle (unclamped).
    pub scissor: Option<[i32; 4]>,
    pub globals_offset: u32,
    pub uniforms_offset: u32,
}

pub(crate) struct Pass {
    /// `None` renders to the window.
    pub target: Option<Image>,
    pub clear: Option<Color>,
    pub cmd_start: usize,
}

#[derive(Default)]
pub(crate) struct FrameData {
    pub quads: Vec<QuadInstance>,
    /// How many `quads` entries are a single triangle (only used for stats).
    pub triangle_instances: u32,
    pub vertices: Vec<Vertex>,
    pub indices: Vec<u32>,
    pub uniforms: Vec<u8>,
    pub passes: Vec<Pass>,
    pub cmds: Vec<DrawCmd>,
}

impl FrameData {
    pub fn reset(&mut self) {
        self.quads.clear();
        self.triangle_instances = 0;
        self.vertices.clear();
        self.indices.clear();
        self.uniforms.clear();
        self.passes.clear();
        self.cmds.clear();
    }

    /// Records where the command that is still accumulating frame geometry
    /// (always the last one) ends. Draws only append, so this is deferred
    /// until a new command starts or the frame is rendered.
    #[inline]
    pub fn close_cmd(&mut self) {
        let quads = self.quads.len() as u32;
        let indices = self.indices.len() as u32;
        if let Some(cmd) = self.cmds.last_mut() {
            match cmd.geometry {
                Geometry::Quads => cmd.end = quads,
                Geometry::Mesh => cmd.end = indices,
                Geometry::Retained { .. } => {}
            }
        }
    }
}

impl FrameData {
    /// Whether running this frame's commands gives the same pixels as running
    /// `other`'s, as long as the textures they start from are the same.
    ///
    /// What's cheap to compare goes first. The quads are by far the most, but
    /// comparing them takes a fraction of the time that recording them did, and it
    /// ends at the first one that moved.
    pub fn same_as(&self, other: &FrameData) -> bool {
        self.quads.len() == other.quads.len()
            && self.cmds.len() == other.cmds.len()
            && self.passes.len() == other.passes.len()
            && self.uniforms == other.uniforms
            && self.passes.iter().zip(&other.passes).all(|(a, b)| a.same_as(b))
            && self.cmds.iter().zip(&other.cmds).all(|(a, b)| a.same_as(b))
            && self.indices == other.indices
            && bytemuck::cast_slice::<_, u8>(&self.vertices) == bytemuck::cast_slice::<_, u8>(&other.vertices)
            && bytemuck::cast_slice::<_, u8>(&self.quads) == bytemuck::cast_slice::<_, u8>(&other.quads)
    }

    /// Whether running this frame twice in a row gives the same pixels twice. Not if
    /// it builds on what the last one left in a canvas: by drawing into one without
    /// clearing it (trails that fade out), or by drawing one before it's redrawn
    /// (feedback effects).
    pub fn is_repeatable(&self) -> bool {
        let target = |i: usize| self.passes[i].target.as_ref().map(Image::id);
        let images = |i: usize| {
            let end = self.passes.get(i + 1).map_or(self.cmds.len(), |p| p.cmd_start);
            self.cmds[self.passes[i].cmd_start..end].iter().map(|cmd| cmd.image)
        };
        repeatable(self.passes.len(), target, |i| self.passes[i].clear.is_some(), images)
    }
}

/// [`FrameData::is_repeatable`] for `passes` passes: the canvas each draws into (or
/// `None` for the window), whether it clears it first, and the images it draws.
fn repeatable<I: Iterator<Item = u64>>(
    passes: usize,
    target: impl Fn(usize) -> Option<u64>,
    clears: impl Fn(usize) -> bool,
    images: impl Fn(usize) -> I,
) -> bool {
    (0..passes).all(|i| {
        let drawn_before = |canvas: u64| (0..i).any(|p| target(p) == Some(canvas));
        let drawn_later = |canvas: u64| (i..passes).any(|p| target(p) == Some(canvas));
        let builds_on_the_last = target(i).is_some_and(|canvas| !clears(i) && !drawn_before(canvas));
        !builds_on_the_last && !images(i).any(|image| drawn_later(image) && !drawn_before(image))
    })
}

impl Pass {
    fn same_as(&self, other: &Pass) -> bool {
        self.cmd_start == other.cmd_start
            && self.clear == other.clear
            && self.target.as_ref().map(Image::id) == other.target.as_ref().map(Image::id)
    }
}

impl DrawCmd {
    /// Resources are compared by address. Both frames hold on to theirs, so none
    /// can have been freed and its address reused.
    fn same_as(&self, other: &DrawCmd) -> bool {
        let geometry = match (&self.geometry, &other.geometry) {
            (Geometry::Quads, Geometry::Quads) | (Geometry::Mesh, Geometry::Mesh) => true,
            (Geometry::Retained { instances: a }, Geometry::Retained { instances: b }) => Arc::ptr_eq(a, b),
            _ => false,
        };
        geometry
            && self.shader.as_ref().map(Arc::as_ptr) == other.shader.as_ref().map(Arc::as_ptr)
            && self.blend == other.blend
            && Arc::ptr_eq(&self.texture, &other.texture)
            && (self.start, self.end) == (other.start, other.end)
            && self.scissor == other.scissor
            && (self.globals_offset, self.uniforms_offset) == (other.globals_offset, other.uniforms_offset)
    }
}

/// Uniform block shared by every draw (`Globals` in WGSL).
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct Globals {
    pub transform: [[f32; 4]; 4],
    pub tint: [f32; 4],
}

pub(crate) const GLOBALS_SIZE: u64 = std::mem::size_of::<Globals>() as u64;
pub(crate) const USER_UNIFORMS_SIZE: u64 = 256;

#[derive(Hash, PartialEq, Eq, Clone, Copy)]
struct PipelineKey {
    shader: u64,
    blend: BlendMode,
    format: wgpu::TextureFormat,
    samples: u32,
    kind: GeomKind,
}

/// Where the window's pixels go this frame.
pub(crate) struct ScreenTarget<'a> {
    pub view: &'a wgpu::TextureView,
    pub resolve: Option<&'a wgpu::TextureView>,
    pub format: wgpu::TextureFormat,
    pub samples: u32,
    pub size: (u32, u32),
}

/// Renderer counters for one frame, from [`Graphics::stats`](super::Graphics::stats).
#[derive(Debug, Clone, Copy, Default)]
pub struct FrameStats {
    /// GPU draw calls issued last frame.
    pub draw_calls: u32,
    /// Render passes (screen + canvas switches) last frame.
    pub passes: u32,
    /// Vertices generated on the CPU last frame, excluding sprite batches
    /// (a sprite, glyph or rectangle counts as four).
    pub vertices: u32,
    /// Triangles submitted last frame (including sprite batches).
    pub triangles: u32,
}

struct GrowBuffer {
    buffer: wgpu::Buffer,
    capacity: u64,
    usage: wgpu::BufferUsages,
    label: &'static str,
}

impl GrowBuffer {
    fn new(
        device: &wgpu::Device,
        label: &'static str,
        usage: wgpu::BufferUsages,
        capacity: u64,
    ) -> Self {
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: capacity,
            usage: usage | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        GrowBuffer {
            buffer,
            capacity,
            usage,
            label,
        }
    }

    /// Makes room for `len` bytes, with a new buffer if this one is too small.
    /// Returns true if it was.
    fn fit(&mut self, gpu: &Gpu, len: usize) -> bool {
        if len as u64 <= self.capacity {
            return false;
        }
        let cap = (len as u64).next_power_of_two();
        *self = GrowBuffer::new(&gpu.device, self.label, self.usage, cap);
        true
    }
}

/// The buffers a frame's data is written into on its way to the GPU.
///
/// `Queue::write_buffer` makes a buffer for each call, copies out of it in a
/// command buffer of its own and frees it once the GPU is done, which on an M1
/// was a fifth of what the main thread did per frame. One of these buffers holds
/// everything a frame uploads. It's written while mapped, the frame's own commands
/// copy out of it, and once the GPU has, it's mapped again for a later frame. Two
/// or three go round.
struct Staging {
    /// Mapped, and waiting to be written.
    free: Vec<wgpu::Buffer>,
    /// Where buffers come back once they're mapped again.
    back: mpsc::Receiver<wgpu::Buffer>,
    done: mpsc::Sender<wgpu::Buffer>,
}

/// One frame's buffer, while it's being filled.
struct Staged {
    buffer: wgpu::Buffer,
    view: wgpu::BufferViewMut,
    used: u64,
}

/// What a frame uploads at the least, so that small frames share buffers.
const STAGING_MIN: u64 = 1 << 16;
/// Each part of a frame starts on a multiple of this, as mapping and copying ask.
const STAGING_ALIGN: u64 = wgpu::MAP_ALIGNMENT;

/// `len` bytes, as the whole words a buffer copy moves.
fn staged_len(len: usize) -> u64 {
    (len as u64).next_multiple_of(STAGING_ALIGN)
}

impl Staging {
    fn new() -> Self {
        let (done, back) = mpsc::channel();
        Staging { free: Vec::new(), back, done }
    }

    /// A mapped buffer with room for `size` bytes.
    fn begin(&mut self, gpu: &Gpu, size: u64) -> Option<Staged> {
        self.free.extend(self.back.try_iter());
        // Frames have outgrown anything smaller, so those are let go.
        self.free.retain(|buffer| buffer.size() >= size);
        let buffer = self.free.pop().unwrap_or_else(|| {
            gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("love2drs frame upload"),
                size: size.next_power_of_two().max(STAGING_MIN),
                usage: wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: true,
            })
        });
        match buffer.slice(..size).get_mapped_range_mut() {
            Ok(view) => Some(Staged { buffer, view, used: 0 }),
            Err(e) => {
                log::warn!("couldn't write to a mapped buffer: {e}");
                None
            }
        }
    }

    /// Hands a frame's buffer to its commands, to come back when they've run.
    fn finish(&self, staged: Staged, encoder: &wgpu::CommandEncoder) {
        let Staged { buffer, view, .. } = staged;
        drop(view);
        buffer.unmap();
        let done = self.done.clone();
        let mapped = buffer.clone();
        encoder.map_buffer_on_submit(&buffer, wgpu::MapMode::Write, .., move |result| {
            if result.is_ok() {
                let _ = done.send(mapped);
            }
        });
    }
}

impl Staged {
    /// Writes `data`, and has `encoder` copy it to the start of `target`.
    fn put(&mut self, encoder: &mut wgpu::CommandEncoder, target: &wgpu::Buffer, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let start = self.used as usize;
        self.view.slice(start..start + data.len()).copy_from_slice(data);
        let len = staged_len(data.len());
        encoder.copy_buffer_to_buffer(&self.buffer, self.used, target, 0, len);
        self.used += len;
    }
}

/// How many of a frame's passes [`GpuTimer`] times.
const TIMED_PASSES: u32 = crate::framelog::GPU_PASSES as u32;
const TIMER_FREE: u8 = 0;
const TIMER_FILLED: u8 = 1;
const TIMER_MAPPING: u8 = 2;
const TIMER_READY: u8 = 3;

/// Times each render pass on the GPU, for `LOVE2DRS_FRAME_LOG`. The answers come
/// back a few frames later, through whichever readback buffer is free.
struct GpuTimer {
    queries: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    readback: Vec<TimerReadback>,
    /// Nanoseconds per timestamp tick.
    period: f32,
}

struct TimerReadback {
    buffer: wgpu::Buffer,
    state: Arc<AtomicU8>,
    passes: u32,
}

impl GpuTimer {
    fn new(gpu: &Gpu) -> Option<Self> {
        if !crate::framelog::enabled() || !gpu.device.features().contains(wgpu::Features::TIMESTAMP_QUERY) {
            return None;
        }
        let size = TIMED_PASSES as u64 * 16;
        let buffer = |label, usage| {
            gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        Some(GpuTimer {
            queries: gpu.device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("love2drs pass times"),
                ty: wgpu::QueryType::Timestamp,
                count: TIMED_PASSES * 2,
            }),
            resolve: buffer(
                "love2drs pass times",
                wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
            ),
            readback: (0..4)
                .map(|_| TimerReadback {
                    buffer: buffer(
                        "love2drs pass times readback",
                        wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    ),
                    state: Arc::new(AtomicU8::new(TIMER_FREE)),
                    passes: 0,
                })
                .collect(),
            period: gpu.queue.get_timestamp_period(),
        })
    }

    /// Hands finished timings to the frame log.
    fn collect(&mut self, gpu: &Gpu) {
        let _ = gpu.device.poll(wgpu::PollType::Poll);
        for r in &mut self.readback {
            if r.state.load(Ordering::Acquire) != TIMER_READY {
                continue;
            }
            if let Ok(view) = r.buffer.slice(..).get_mapped_range() {
                let ticks: &[u64] = bytemuck::cast_slice(&view[..r.passes as usize * 16]);
                let nanos: Vec<u64> = ticks
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|[begin, end]| (end.saturating_sub(*begin) as f64 * self.period as f64) as u64)
                    .collect();
                crate::framelog::gpu_frame(&nanos);
            }
            r.buffer.unmap();
            r.state.store(TIMER_FREE, Ordering::Release);
        }
    }

    /// Copies this frame's timestamps to a free readback buffer, if there is one.
    fn resolve(&mut self, passes: u32, encoder: &mut wgpu::CommandEncoder) {
        let Some(r) = self.readback.iter_mut().find(|r| r.state.load(Ordering::Acquire) == TIMER_FREE) else {
            return;
        };
        if passes == 0 {
            return;
        }
        encoder.resolve_query_set(&self.queries, 0..passes * 2, &self.resolve, 0);
        encoder.copy_buffer_to_buffer(&self.resolve, 0, &r.buffer, 0, passes as u64 * 16);
        r.passes = passes;
        r.state.store(TIMER_FILLED, Ordering::Release);
    }

    /// Asks for the buffers filled by commands that have now been submitted.
    fn submitted(&mut self) {
        for r in &self.readback {
            if r.state.load(Ordering::Acquire) != TIMER_FILLED {
                continue;
            }
            r.state.store(TIMER_MAPPING, Ordering::Release);
            let state = r.state.clone();
            r.buffer.slice(..).map_async(wgpu::MapMode::Read, move |result| {
                state.store(if result.is_ok() { TIMER_READY } else { TIMER_FREE }, Ordering::Release);
            });
        }
    }
}

pub(crate) struct Renderer {
    gpu: Arc<Gpu>,
    timer: Option<GpuTimer>,
    uniform_layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    default_module: wgpu::ShaderModule,
    pipelines: HashMap<PipelineKey, wgpu::RenderPipeline, FxBuild>,
    instance_buffer: GrowBuffer,
    vertex_buffer: GrowBuffer,
    index_buffer: GrowBuffer,
    uniform_buffer: GrowBuffer,
    /// The two triangles every quad instance is drawn as, so that its corners are
    /// worked out once each and not six times for the four of them.
    quad_indices: wgpu::Buffer,
    staging: Staging,
    uniform_bind_group: wgpu::BindGroup,
    pub uniform_align: u32,
    /// Scratch for [`plan_clears`], kept so a frame doesn't allocate.
    clears: Vec<PassClear>,
}

/// What a recorded pass turns into: left out, or run with this clear color.
#[derive(Debug, Clone, Copy, PartialEq)]
enum PassClear {
    Skip,
    Run(Option<Color>),
}

/// Works out each pass's clear, folding a screen pass that only clears into the
/// next one that draws to the screen.
///
/// A frame starts by clearing the screen, and a game that draws into canvases
/// first only comes back to the screen afterwards. Recorded as it happened, that's
/// a pass that clears the screen and a later one that loads it back to draw on.
/// On a phone's GPU each costs a trip through the whole framebuffer, where one
/// pass that starts cleared costs neither. Nothing can read the screen in
/// between, so moving the clear is safe. Canvases can be read, so theirs stay put.
fn plan_clears(passes: &[Pass], cmd_count: usize, plan: &mut Vec<PassClear>) {
    plan.clear();
    plan.extend(passes.iter().map(|p| PassClear::Run(p.clear)));
    for i in 0..passes.len() {
        let end = passes.get(i + 1).map_or(cmd_count, |p| p.cmd_start);
        let PassClear::Run(Some(clear)) = plan[i] else {
            continue;
        };
        if passes[i].target.is_some() || passes[i].cmd_start != end {
            continue;
        }
        if let Some(next) = (i + 1..passes.len()).find(|&j| passes[j].target.is_none()) {
            plan[i] = PassClear::Skip;
            if plan[next] == PassClear::Run(None) {
                plan[next] = PassClear::Run(Some(clear));
            }
        }
    }
}

/// Whether pass `i` has draws, or a clear of its own.
fn pass_runs(passes: &[Pass], cmd_count: usize, plan: &[PassClear], i: usize) -> bool {
    let end = passes.get(i + 1).map_or(cmd_count, |p| p.cmd_start);
    match plan[i] {
        PassClear::Skip => false,
        PassClear::Run(clear) => clear.is_some() || passes[i].cmd_start != end,
    }
}

/// The last pass that draws to the window, after which nothing needs its samples.
fn last_screen_pass(passes: &[Pass], cmd_count: usize, plan: &[PassClear]) -> Option<usize> {
    (0..passes.len()).rfind(|&i| passes[i].target.is_none() && pass_runs(passes, cmd_count, plan, i))
}

/// Whether the window is drawn in more than one pass, so that what the first draws
/// has to be kept for the next.
pub(crate) fn screen_needs_storage(frame: &FrameData) -> bool {
    let mut plan = Vec::new();
    plan_clears(&frame.passes, frame.cmds.len(), &mut plan);
    let on_screen = |i: &usize| {
        frame.passes[*i].target.is_none() && pass_runs(&frame.passes, frame.cmds.len(), &plan, *i)
    };
    (0..frame.passes.len()).filter(on_screen).count() > 1
}

impl Renderer {
    pub fn new(gpu: Arc<Gpu>) -> Self {
        let device = &gpu.device;
        let uniform_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("love2drs uniforms layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: wgpu::BufferSize::new(GLOBALS_SIZE),
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: wgpu::BufferSize::new(USER_UNIFORMS_SIZE),
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("love2drs pipeline layout"),
            bind_group_layouts: &[Some(&uniform_layout), Some(&gpu.texture_layout)],
            immediate_size: 0,
        });
        let default_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("love2drs default shader"),
            source: wgpu::ShaderSource::Wgsl(format!("{PRELUDE}\n{DEFAULT_EFFECT}").into()),
        });
        let uniform_align = device.limits().min_uniform_buffer_offset_alignment.max(256);
        let instance_buffer = GrowBuffer::new(
            device,
            "love2drs quads",
            wgpu::BufferUsages::VERTEX,
            1 << 20,
        );
        let vertex_buffer = GrowBuffer::new(
            device,
            "love2drs mesh vertices",
            wgpu::BufferUsages::VERTEX,
            1 << 16,
        );
        let index_buffer = GrowBuffer::new(
            device,
            "love2drs mesh indices",
            wgpu::BufferUsages::INDEX,
            1 << 16,
        );
        let uniform_buffer = GrowBuffer::new(
            device,
            "love2drs uniforms",
            wgpu::BufferUsages::UNIFORM,
            1 << 16,
        );
        let quad_indices = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("love2drs quad indices"),
            size: std::mem::size_of_val(&QUAD_INDICES) as u64,
            usage: wgpu::BufferUsages::INDEX,
            mapped_at_creation: true,
        });
        match quad_indices.slice(..).get_mapped_range_mut() {
            Ok(mut view) => view.slice(..).copy_from_slice(bytemuck::cast_slice(&QUAD_INDICES)),
            // Only a lost device does this, which ends the game by itself.
            Err(e) => log::error!("can't write to a new buffer: {e}"),
        }
        quad_indices.unmap();
        let uniform_bind_group =
            Self::make_uniform_bind_group(device, &uniform_layout, &uniform_buffer.buffer);
        Renderer {
            timer: GpuTimer::new(&gpu),
            gpu,
            uniform_layout,
            pipeline_layout,
            default_module,
            pipelines: HashMap::default(),
            instance_buffer,
            vertex_buffer,
            index_buffer,
            uniform_buffer,
            quad_indices,
            staging: Staging::new(),
            uniform_bind_group,
            uniform_align,
            clears: Vec::new(),
        }
    }

    fn make_uniform_bind_group(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        buffer: &wgpu::Buffer,
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("love2drs uniforms"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer,
                        offset: 0,
                        size: wgpu::BufferSize::new(GLOBALS_SIZE),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer,
                        offset: 0,
                        size: wgpu::BufferSize::new(USER_UNIFORMS_SIZE),
                    }),
                },
            ],
        })
    }

    /// Builds the WGSL module for a custom shader `effect`.
    /// The user's code comes first so compiler error line numbers match it.
    pub fn shader_source(effect: &str) -> String {
        format!("{effect}\n{PRELUDE}")
    }

    fn ensure_pipeline(&mut self, key: PipelineKey, shader: Option<&ShaderInner>) {
        if self.pipelines.contains_key(&key) {
            return;
        }
        let module = shader.map(|s| &s.module).unwrap_or(&self.default_module);
        let (entry_point, layout) = match key.kind {
            GeomKind::Quads => (
                "vs_quad",
                wgpu::VertexBufferLayout {
                    array_stride: INSTANCE_SIZE,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &QUAD_ATTRIBUTES,
                },
            ),
            GeomKind::Mesh => (
                "vs_main",
                wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<Vertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &MESH_ATTRIBUTES,
                },
            ),
        };
        let pipeline = self
            .gpu
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("love2drs pipeline"),
                layout: Some(&self.pipeline_layout),
                vertex: wgpu::VertexState {
                    module,
                    entry_point: Some(entry_point),
                    compilation_options: Default::default(),
                    buffers: &[Some(layout)],
                },
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    cull_mode: None,
                    ..Default::default()
                },
                depth_stencil: None,
                multisample: wgpu::MultisampleState {
                    count: key.samples,
                    mask: !0,
                    alpha_to_coverage_enabled: false,
                },
                fragment: Some(wgpu::FragmentState {
                    module,
                    entry_point: Some("fs_main"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: key.format,
                        blend: key.blend.to_wgpu(),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            });
        self.pipelines.insert(key, pipeline);
    }

    /// Eagerly builds a pipeline for a freshly compiled custom shader so that
    /// binding errors surface at creation time (inside an error scope).
    pub fn validate_shader(
        &mut self,
        shader: &ShaderInner,
        format: wgpu::TextureFormat,
        samples: u32,
    ) {
        for kind in [GeomKind::Quads, GeomKind::Mesh] {
            let key = PipelineKey {
                shader: shader.id,
                blend: BlendMode::Alpha,
                format,
                samples,
                kind,
            };
            self.ensure_pipeline(key, Some(shader));
        }
    }

    /// Uploads the frame and records every pass into `encoder`.
    pub fn render(
        &mut self,
        frame: &FrameData,
        screen: Option<&ScreenTarget>,
        encoder: &mut wgpu::CommandEncoder,
    ) -> FrameStats {
        let mut stats = FrameStats {
            vertices: frame.vertices.len() as u32 + frame.quads.len() as u32 * 4
                - frame.triangle_instances,
            ..Default::default()
        };
        if let Some(timer) = &mut self.timer {
            timer.collect(&self.gpu);
        }

        let quads: &[u8] = bytemuck::cast_slice(&frame.quads);
        let vertices: &[u8] = bytemuck::cast_slice(&frame.vertices);
        let indices: &[u8] = bytemuck::cast_slice(&frame.indices);
        self.instance_buffer.fit(&self.gpu, quads.len());
        self.vertex_buffer.fit(&self.gpu, vertices.len());
        self.index_buffer.fit(&self.gpu, indices.len());
        if self.uniform_buffer.fit(&self.gpu, frame.uniforms.len()) {
            self.uniform_bind_group = Self::make_uniform_bind_group(
                &self.gpu.device,
                &self.uniform_layout,
                &self.uniform_buffer.buffer,
            );
        }
        let uploads = [
            (&self.instance_buffer, quads),
            (&self.vertex_buffer, vertices),
            (&self.index_buffer, indices),
            (&self.uniform_buffer, &frame.uniforms[..]),
        ];
        let size: u64 = uploads.iter().map(|(_, data)| staged_len(data.len())).sum();
        match (size > 0).then(|| self.staging.begin(&self.gpu, size)) {
            Some(Some(mut staged)) => {
                for (target, data) in uploads {
                    staged.put(encoder, &target.buffer, data);
                }
                self.staging.finish(staged, encoder);
            }
            // The slow way still gets the frame drawn.
            Some(None) => {
                for (target, data) in uploads {
                    if !data.is_empty() {
                        self.gpu.queue.write_buffer(&target.buffer, 0, data);
                    }
                }
            }
            None => {}
        }

        let pass_range = |i: usize| {
            let start = frame.passes[i].cmd_start;
            let end = frame
                .passes
                .get(i + 1)
                .map_or(frame.cmds.len(), |p| p.cmd_start);
            start..end
        };
        let target_info = |pass: &Pass| -> Option<(wgpu::TextureFormat, u32)> {
            match &pass.target {
                Some(_) => Some((IMAGE_FORMAT, 1)),
                None => screen.map(|s| (s.format, s.samples)),
            }
        };

        // Create any pipelines this frame needs before borrowing them immutably.
        for (i, pass) in frame.passes.iter().enumerate() {
            let Some((format, samples)) = target_info(pass) else {
                continue;
            };
            let mut last = None;
            for cmd in &frame.cmds[pass_range(i)] {
                let key = PipelineKey {
                    shader: cmd.shader.as_ref().map_or(0, |s| s.id),
                    blend: cmd.blend,
                    format,
                    samples,
                    kind: cmd.geometry.kind(),
                };
                if last != Some(key) {
                    self.ensure_pipeline(key, cmd.shader.as_deref());
                    last = Some(key);
                }
            }
        }

        let mut clears = std::mem::take(&mut self.clears);
        plan_clears(&frame.passes, frame.cmds.len(), &mut clears);
        let last_on_screen = last_screen_pass(&frame.passes, frame.cmds.len(), &clears);
        for (i, pass) in frame.passes.iter().enumerate() {
            let Some((format, samples)) = target_info(pass) else {
                continue;
            };
            let range = pass_range(i);
            let PassClear::Run(clear) = clears[i] else {
                continue;
            };
            if !pass_runs(&frame.passes, frame.cmds.len(), &clears, i) {
                continue;
            }
            // The samples of an anti-aliased screen are only needed until they're
            // averaged into the window, after the last pass that draws to it. Keeping
            // them would have a phone's GPU write all four per pixel out to memory.
            let (view, resolve, store, size) = match (&pass.target, screen) {
                (Some(img), _) => (&img.inner.view, None, wgpu::StoreOp::Store, (img.width(), img.height())),
                (None, Some(s)) => match s.resolve {
                    Some(window) if Some(i) == last_on_screen => {
                        (s.view, Some(window), wgpu::StoreOp::Discard, s.size)
                    }
                    _ => (s.view, None, wgpu::StoreOp::Store, s.size),
                },
                (None, None) => continue,
            };
            let load = match clear {
                Some(c) => wgpu::LoadOp::Clear(c.to_wgpu()),
                None => wgpu::LoadOp::Load,
            };
            let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("love2drs pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: resolve,
                    ops: wgpu::Operations {
                        load,
                        store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: self.timer.as_ref().filter(|_| stats.passes < TIMED_PASSES).map(|t| {
                    wgpu::RenderPassTimestampWrites {
                        query_set: &t.queries,
                        beginning_of_pass_write_index: Some(stats.passes * 2),
                        end_of_pass_write_index: Some(stats.passes * 2 + 1),
                    }
                }),
                occlusion_query_set: None,
                multiview_mask: None,
            });
            stats.passes += 1;

            let mut last_pipeline: Option<PipelineKey> = None;
            let mut last_texture: *const wgpu::BindGroup = std::ptr::null();
            let mut last_uniforms: Option<(u32, u32)> = None;
            let mut last_scissor: Option<[u32; 4]> = None;
            // Whose index buffer is bound.
            let mut indices: Option<GeomKind> = None;

            for cmd in &frame.cmds[range] {
                if cmd.end <= cmd.start {
                    continue;
                }
                let scissor = clamp_scissor(cmd.scissor, size);
                if scissor[2] == 0 || scissor[3] == 0 {
                    continue;
                }
                let key = PipelineKey {
                    shader: cmd.shader.as_ref().map_or(0, |s| s.id),
                    blend: cmd.blend,
                    format,
                    samples,
                    kind: cmd.geometry.kind(),
                };
                if last_pipeline != Some(key) {
                    rpass.set_pipeline(&self.pipelines[&key]);
                    last_pipeline = Some(key);
                }
                if last_uniforms != Some((cmd.globals_offset, cmd.uniforms_offset)) {
                    rpass.set_bind_group(
                        0,
                        &self.uniform_bind_group,
                        &[cmd.globals_offset, cmd.uniforms_offset],
                    );
                    last_uniforms = Some((cmd.globals_offset, cmd.uniforms_offset));
                }
                if last_texture != Arc::as_ptr(&cmd.texture) {
                    rpass.set_bind_group(1, &*cmd.texture, &[]);
                    last_texture = Arc::as_ptr(&cmd.texture);
                }
                if last_scissor != Some(scissor) {
                    rpass.set_scissor_rect(scissor[0], scissor[1], scissor[2], scissor[3]);
                    last_scissor = Some(scissor);
                }
                let count = cmd.end - cmd.start;
                match &cmd.geometry {
                    Geometry::Mesh => {
                        if indices != Some(GeomKind::Mesh) {
                            rpass.set_vertex_buffer(0, self.vertex_buffer.buffer.slice(..));
                            rpass.set_index_buffer(
                                self.index_buffer.buffer.slice(..),
                                wgpu::IndexFormat::Uint32,
                            );
                            indices = Some(GeomKind::Mesh);
                        }
                        rpass.draw_indexed(cmd.start..cmd.end, 0, 0..1);
                        stats.triangles += count / 3;
                    }
                    Geometry::Quads | Geometry::Retained { .. } => {
                        let buffer = match &cmd.geometry {
                            Geometry::Retained { instances } => &**instances,
                            _ => &self.instance_buffer.buffer,
                        };
                        // Offsetting the binding instead of passing a first
                        // instance works on every backend, including WebGL2.
                        let start = cmd.start as u64 * INSTANCE_SIZE;
                        let end = cmd.end as u64 * INSTANCE_SIZE;
                        rpass.set_vertex_buffer(0, buffer.slice(start..end));
                        if indices != Some(GeomKind::Quads) {
                            rpass.set_index_buffer(self.quad_indices.slice(..), wgpu::IndexFormat::Uint16);
                            indices = Some(GeomKind::Quads);
                        }
                        rpass.draw_indexed(0..6, 0, 0..count);
                        stats.triangles += count * 2;
                    }
                }
                stats.draw_calls += 1;
            }
        }
        self.clears = clears;
        // Triangle instances were counted as two triangles above.
        stats.triangles = stats.triangles.saturating_sub(frame.triangle_instances);
        if let Some(timer) = &mut self.timer {
            timer.resolve(stats.passes.min(TIMED_PASSES), encoder);
        }
        stats
    }

    /// The commands recorded by [`Renderer::render`] were handed to the GPU.
    pub fn submitted(&mut self) {
        if let Some(timer) = &mut self.timer {
            timer.submitted();
        }
    }
}

/// Corners 0 to 3 are `p0`, `p1`, `p2` and the one across from `p0`.
const QUAD_INDICES: [u16; 6] = [0, 1, 3, 0, 3, 2];
const QUAD_ATTRIBUTES: [wgpu::VertexAttribute; 6] = wgpu::vertex_attr_array![
    0 => Float32x2, 1 => Float32x2, 2 => Float32x2, 3 => Float32x4, 4 => Unorm8x4, 5 => Uint32
];
const MESH_ATTRIBUTES: [wgpu::VertexAttribute; 3] =
    wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2, 2 => Unorm8x4];

fn clamp_scissor(scissor: Option<[i32; 4]>, (w, h): (u32, u32)) -> [u32; 4] {
    match scissor {
        None => [0, 0, w, h],
        Some([x, y, sw, sh]) => {
            let x0 = x.clamp(0, w as i32);
            let y0 = y.clamp(0, h as i32);
            let x1 = (x + sw).clamp(0, w as i32);
            let y1 = (y + sh).clamp(0, h as i32);
            [
                x0 as u32,
                y0 as u32,
                (x1 - x0).max(0) as u32,
                (y1 - y0).max(0) as u32,
            ]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pass(clear: Option<Color>, cmd_start: usize) -> Pass {
        Pass {
            target: None,
            clear,
            cmd_start,
        }
    }

    fn planned(passes: &[Pass], cmds: usize) -> Vec<PassClear> {
        let mut plan = Vec::new();
        plan_clears(passes, cmds, &mut plan);
        plan
    }

    #[test]
    fn a_screen_pass_that_only_clears_joins_the_next_one() {
        let red = Some(Color::rgb(1.0, 0.0, 0.0));
        // Clear, (canvas work recorded elsewhere), then drawing on the screen.
        let plan = planned(&[pass(red, 0), pass(None, 0)], 3);
        assert_eq!(plan, vec![PassClear::Skip, PassClear::Run(red)]);
        // A chain of them leaves one pass.
        let plan = planned(&[pass(red, 0), pass(None, 0), pass(None, 0)], 2);
        assert_eq!(plan, vec![PassClear::Skip, PassClear::Skip, PassClear::Run(red)]);
    }

    #[test]
    fn only_the_last_pass_on_the_screen_can_let_go_of_its_samples() {
        let red = Some(Color::rgb(1.0, 0.0, 0.0));
        let last = |passes: &[Pass], cmds: usize| last_screen_pass(passes, cmds, &planned(passes, cmds));
        assert_eq!(last(&[pass(red, 0)], 3), Some(0));
        // Back on the screen with nothing drawn: that pass never runs.
        assert_eq!(last(&[pass(red, 0), pass(None, 3)], 3), Some(0));
        assert_eq!(last(&[pass(red, 0), pass(None, 2)], 3), Some(1));

        let frame = |passes: Vec<Pass>| FrameData { passes, ..Default::default() };
        assert!(!screen_needs_storage(&frame(vec![pass(red, 0), pass(None, 0)])));
    }

    #[test]
    fn a_frame_that_builds_on_the_last_one_isnt_repeatable() {
        const WINDOW: Option<u64> = None;
        const A: u64 = 7;
        const B: u64 = 8;
        let check = |passes: &[(Option<u64>, bool, &[u64])]| {
            let images = |i: usize| passes[i].2.iter().copied();
            repeatable(passes.len(), |i| passes[i].0, |i| passes[i].1, images)
        };
        assert!(check(&[]));
        assert!(check(&[(WINDOW, true, &[1, 2])]));
        // A canvas made anew each frame, and one that was finished before this frame.
        assert!(check(&[(Some(A), true, &[1]), (WINDOW, true, &[A])]));
        assert!(check(&[(WINDOW, true, &[A])]));
        // Going back to a canvas after it was cleared.
        assert!(check(&[(Some(A), true, &[1]), (Some(B), true, &[A]), (Some(A), false, &[B])]));
        // Trails: drawn on top of the last frame's.
        assert!(!check(&[(Some(A), false, &[1]), (WINDOW, true, &[A])]));
        // Feedback: B still has the last frame's picture when A draws it.
        assert!(!check(&[(Some(A), true, &[B]), (Some(B), true, &[A]), (WINDOW, true, &[B])]));
        // The window gets a canvas before its new picture is drawn.
        assert!(!check(&[(WINDOW, true, &[A]), (Some(A), true, &[1])]));
    }

    #[test]
    fn a_later_clear_wins_and_drawing_keeps_its_pass() {
        let (red, blue) = (Some(Color::rgb(1.0, 0.0, 0.0)), Some(Color::rgb(0.0, 0.0, 1.0)));
        assert_eq!(
            planned(&[pass(red, 0), pass(blue, 0)], 1),
            vec![PassClear::Skip, PassClear::Run(blue)]
        );
        // The first pass drew something, so it has to run as recorded.
        assert_eq!(
            planned(&[pass(red, 0), pass(None, 2)], 4),
            vec![PassClear::Run(red), PassClear::Run(None)]
        );
        // Nothing follows on the screen: the clear still has to happen.
        assert_eq!(planned(&[pass(red, 0)], 0), vec![PassClear::Run(red)]);
    }

    #[test]
    fn quad_instance_layout_matches_attributes() {
        // The vertex layout (QUAD_ATTRIBUTES) and the WGSL in `vs_quad` assume
        // this exact 48-byte layout.
        assert_eq!(INSTANCE_SIZE, 48);
        assert_eq!(std::mem::offset_of!(QuadInstance, uv), 24);
        assert_eq!(std::mem::offset_of!(QuadInstance, color), 40);
        assert_eq!(std::mem::offset_of!(QuadInstance, kind), 44);
        let last = QUAD_ATTRIBUTES.last().unwrap();
        assert_eq!(last.offset + last.format.size(), INSTANCE_SIZE);
    }
}
