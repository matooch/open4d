//! The raster engine: resources, passes, readback and outputs (docs/specs/RENDER.md R21).

use std::cell::{Cell, OnceCell};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytemuck::{Pod, Zeroable};
use forge_image::{AlphaMode, Image};
use forge_material::TextureSampler;
use forge_material::ir::ShadingGraph;
use forge_render_api::{
    Aov, Background, Control, Instance, Lighting, MeshData, Projection, RenderEngine, RenderError,
    RenderEvent, RenderOutput, RenderSettings, RenderStats, Snapshot,
};
use forge_render_gpu::pack::{GpuLight, Packed};
use glam::{DVec3, Mat4};
use wgpu::util::DeviceExt;

use crate::frame;
use crate::framegraph::FrameGraph;
use crate::hybrid::{
    AmbientGpu, AmbientSignal, BounceSignal, HybridView, MaterialGpu, PrimaryPixels, PrimarySource,
    ShadowSignal,
};
use crate::ray::BackendKind;
use crate::shadow::{self, ATLAS_X, ATLAS_Y, ShadowPlan, TILE_PX};

#[cfg(test)]
#[path = "scene_cache_tests.rs"]
mod scene_cache_tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutputAttachment {
    Beauty,
    Shadow,
    G0,
    G1,
    Diffuse,
    Specular,
    Albedo,
}

fn output_attachments(aovs: &[Aov], primary_read: bool) -> Vec<OutputAttachment> {
    use OutputAttachment::*;
    let mut attachments = vec![Beauty];
    if aovs.contains(&Aov::Shadow) {
        attachments.push(Shadow);
    }
    if !primary_read {
        if aovs.iter().any(|a| {
            matches!(
                a,
                Aov::Depth
                    | Aov::Normal
                    | Aov::Position
                    | Aov::ObjectId
                    | Aov::MaterialId
                    | Aov::Shadow
                    | Aov::Emission
            )
        }) {
            attachments.push(G0);
        }
        if aovs
            .iter()
            .any(|a| matches!(a, Aov::Normal | Aov::ObjectId))
        {
            attachments.push(G1);
        }
    }
    if aovs
        .iter()
        .any(|a| matches!(a, Aov::Diffuse | Aov::Specular | Aov::Emission))
    {
        attachments.extend([Diffuse, Specular]);
    }
    if aovs.contains(&Aov::Albedo) {
        attachments.push(Albedo);
    }
    attachments
}

#[cfg(test)]
#[test]
fn raster_output_copies_only_requested_attachments() {
    use OutputAttachment::*;
    assert_eq!(output_attachments(&[], false), [Beauty]);
    assert_eq!(output_attachments(&[], true), [Beauty]);
    assert_eq!(
        output_attachments(&[Aov::Shadow], false),
        [Beauty, Shadow, G0]
    );
    assert_eq!(
        output_attachments(&[Aov::ObjectId], false),
        [Beauty, G0, G1]
    );
    assert_eq!(output_attachments(&[Aov::Albedo], false), [Beauty, Albedo]);
    assert_eq!(
        output_attachments(&[Aov::Shadow, Aov::Normal, Aov::Emission], true),
        [Beauty, Shadow, Diffuse, Specular]
    );
    assert_eq!(
        output_attachments(&[Aov::Emission], false),
        [Beauty, G0, Diffuse, Specular]
    );
}

/// Synchronized host time for a named render phase. Repeated phases (TAA) are summed.
#[derive(Clone, Debug)]
pub struct PassTiming {
    pub name: &'static str,
    pub elapsed: Duration,
}

struct Profile {
    start: Instant,
    passes: Vec<PassTiming>,
}

impl Profile {
    fn record(&mut self, name: &'static str, elapsed: Duration) {
        if let Some(pass) = self.passes.iter_mut().find(|pass| pass.name == name) {
            pass.elapsed += elapsed;
        } else {
            self.passes.push(PassTiming { name, elapsed });
        }
    }
}

fn wait_for_gpu(device: &wgpu::Device) -> Result<(), RenderError> {
    device
        .poll(wgpu::PollType::wait_indefinitely())
        .map_err(|e| RenderError::Output(format!("pass timing GPU wait: {e}")))?;
    Ok(())
}

/// No submits, waits or clock reads in the ordinary render path.
fn finish_phase(
    profile: &mut Option<Profile>,
    device: &wgpu::Device,
    name: &'static str,
) -> Result<(), RenderError> {
    if let Some(profile) = profile {
        wait_for_gpu(device)?;
        let now = Instant::now();
        let elapsed = now - profile.start;
        profile.record(name, elapsed);
        profile.start = now;
    }
    Ok(())
}

/// One shadow map descriptor, 416 bytes (R21.4).
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct ShadowGpu {
    /// Six matrices of four columns each: tile 0 (or the cube's six faces).
    m: [[f32; 4]; 24],
    /// Light index, cube, tile, soft.
    params: [u32; 4],
    /// Depth bias in `x`.
    bias: [f32; 4],
}

impl ShadowGpu {
    fn new(plan: &ShadowPlan) -> ShadowGpu {
        let mut m = [[0.0f32; 4]; 24];
        for (t, (_, mat)) in plan.tiles.iter().enumerate() {
            for c in 0..4 {
                m[t * 4 + c].copy_from_slice(&mat[c * 4..c * 4 + 4]);
            }
        }
        ShadowGpu {
            m,
            params: [
                plan.light as u32,
                u32::from(plan.cube),
                plan.tiles.first().map(|t| t.0).unwrap_or(0),
                u32::from(plan.soft),
            ],
            bias: [2e-3, 0.0, 0.0, 0.0],
        }
    }
}

/// A wgpu real-time raster engine. Create with [`RtEngine::new`], or share a device with
/// [`RtEngine::with_device`].
#[derive(Clone)]
pub struct RtEngine {
    device: wgpu::Device,
    queue: wgpu::Queue,
    raster_scene: Arc<Mutex<Option<Arc<RasterScene>>>>,
    raster_program: Arc<Mutex<Option<Arc<RasterProgram>>>>,
    hybrid: Arc<Mutex<HybridView>>,
}

struct RasterProgram {
    source: String,
    bitmap_count: usize,
    geometry_layout: wgpu::BindGroupLayout,
    lighting_layout: wgpu::BindGroupLayout,
    bitmap_layout: wgpu::BindGroupLayout,
    gbuffer: wgpu::RenderPipeline,
    shadow_pipeline: wgpu::RenderPipeline,
    lighting: wgpu::RenderPipeline,
    split_pass: wgpu::RenderPipeline,
    ssr_pass: wgpu::RenderPipeline,
    albedo_pass: wgpu::RenderPipeline,
}

/// One immutable flat geometry upload. Do not retain the CPU copies of the packed triangles
/// or unused BVH; only the object-ID AOV needs a CPU-side triangle-index lookup.
struct RasterScene {
    meshes: Vec<MeshData>,
    instances: Vec<Instance>,
    tris: wgpu::Buffer,
    object_ids: Vec<f32>,
    bounds: shadow::Bounds,
    scale: f64,
    triangles: usize,
}

impl RasterScene {
    fn matches(&self, snapshot: &Snapshot) -> bool {
        // Compare the packed inputs bit-for-bit, including signed zero in normal/UV data.
        fn same_bytes<T: Pod>(a: &[T], b: &[T]) -> bool {
            bytemuck::cast_slice::<_, u8>(a) == bytemuck::cast_slice::<_, u8>(b)
        }
        self.instances.len() == snapshot.instances.len()
            && self
                .instances
                .iter()
                .zip(&snapshot.instances)
                .all(|(a, b)| {
                    (a.mesh, a.material, a.object_id) == (b.mesh, b.material, b.object_id)
                        && same_bytes(&a.transform, &b.transform)
                })
            && self.meshes.len() == snapshot.meshes.len()
            && self.meshes.iter().zip(&snapshot.meshes).all(|(a, b)| {
                same_bytes(&a.positions, &b.positions)
                    && same_bytes(&a.triangles, &b.triangles)
                    && same_bytes(&a.normals, &b.normals)
                    && same_bytes(&a.uvs, &b.uvs)
            })
    }
}

/// One frame's targets (R21.3). Two G-buffer targets keep the pass inside Metal's 32-byte
/// per-sample colour-attachment limit; the light split gets its own pass when a pass is asked
/// for.
struct Targets {
    g: Vec<wgpu::Texture>,
    g_views: Vec<wgpu::TextureView>,
    _depth: wgpu::Texture,
    depth_view: wgpu::TextureView,
    beauty: wgpu::Texture,
    beauty_view: wgpu::TextureView,
    /// The screen-space reflection pass's output (R22.3), read back in place of `beauty`.
    beauty_ssr: wgpu::Texture,
    beauty_ssr_view: wgpu::TextureView,
    shadow: wgpu::Texture,
    shadow_view: wgpu::TextureView,
    split: Vec<wgpu::Texture>,
    split_views: Vec<wgpu::TextureView>,
    albedo: wgpu::Texture,
    albedo_view: wgpu::TextureView,
}

impl RtEngine {
    /// The default adapter; `Err` carries the reason there is none.
    pub fn new() -> Result<RtEngine, RenderError> {
        let (device, queue) = crate::request_rt_device()
            .map_err(|e| RenderError::Unsupported(format!("no GPU adapter: {e}")))?;
        Ok(Self::with_device(device, queue))
    }

    pub fn with_device(device: wgpu::Device, queue: wgpu::Queue) -> RtEngine {
        RtEngine {
            device,
            queue,
            raster_scene: Arc::default(),
            raster_program: Arc::default(),
            hybrid: Arc::new(Mutex::new(HybridView::default())),
        }
    }

    fn compiled_raster_program(
        &self,
        source: String,
        bitmap_count: usize,
        compile: impl FnOnce(String, usize) -> Result<RasterProgram, RenderError>,
    ) -> Result<Arc<RasterProgram>, RenderError> {
        let mut cached = self
            .raster_program
            .lock()
            .map_err(|_| RenderError::Unsupported("raster program cache lock poisoned".into()))?;
        if let Some(program) = cached
            .as_ref()
            .filter(|program| program.bitmap_count == bitmap_count && program.source == source)
        {
            return Ok(Arc::clone(program));
        }
        let program = Arc::new(compile(source, bitmap_count)?);
        *cached = Some(Arc::clone(&program));
        Ok(program)
    }

    fn raster_geometry(
        &self,
        snapshot: &Snapshot,
        default_light: bool,
    ) -> Result<Arc<RasterScene>, RenderError> {
        let mut cached = self
            .raster_scene
            .lock()
            .map_err(|_| RenderError::Unsupported("raster scene cache lock poisoned".into()))?;
        if let Some(scene) = cached.as_ref().filter(|scene| scene.matches(snapshot)) {
            return Ok(Arc::clone(scene));
        }
        let packed = Packed::build(snapshot, default_light)?;
        let contents = bytemuck::cast_slice(&packed.tris);
        let limits = self.device.limits();
        let limit = limits
            .max_buffer_size
            .min(limits.max_storage_buffer_binding_size);
        if contents.len() as u64 > limit {
            return Err(RenderError::Unsupported(format!(
                "raster triangle buffer needs {} bytes; device limit is {limit}",
                contents.len()
            )));
        }
        let scene = Arc::new(RasterScene {
            meshes: snapshot.meshes.clone(),
            instances: snapshot.instances.clone(),
            tris: self
                .device
                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("raster triangles"),
                    contents,
                    usage: wgpu::BufferUsages::STORAGE,
                }),
            object_ids: packed.tris.iter().map(|tri| tri.ids[1]).collect(),
            bounds: shadow::scene_bounds(&packed),
            scale: packed.scale,
            triangles: packed.triangles,
        });
        *cached = Some(Arc::clone(&scene));
        Ok(scene)
    }

    fn upload_hybrid(
        &self,
        w: u32,
        h: u32,
        shadows: &ShadowSignal,
        ao: &AmbientSignal,
        reflections: &BounceSignal,
        gi: &BounceSignal,
    ) -> wgpu::TextureView {
        let layer_count = 2 * u32::from(!shadows.is_empty())
            + u32::from(!ao.is_empty())
            + u32::from(!reflections.is_empty())
            + u32::from(!gi.is_empty());
        let ao_only = layer_count == 1 && !ao.is_empty();
        let size = wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: layer_count,
        };
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("ray-traced lighting"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: if ao_only {
                wgpu::TextureFormat::R32Float
            } else {
                wgpu::TextureFormat::Rgba32Float
            },
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let write_layer = |index, bytes: &[u8], bytes_per_pixel| {
            let mut copy = texture.as_image_copy();
            copy.origin.z = index;
            self.queue.write_texture(
                copy,
                bytes,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(w * bytes_per_pixel),
                    rows_per_image: Some(h),
                },
                wgpu::Extent3d {
                    depth_or_array_layers: 1,
                    ..size
                },
            );
        };
        let mut encoder = None;
        let copy_encoder = || self.device.create_command_encoder(&Default::default());
        let shadow_layers = 2 * u32::from(!shadows.is_empty());
        match shadows {
            ShadowSignal::Cpu(shadows) => {
                for layer in 0..shadow_layers {
                    let start = layer as usize * 4;
                    let pixels: Vec<[f32; 4]> = shadows
                        .iter()
                        .map(|p| p[start..][..4].try_into().expect("four layer channels"))
                        .collect();
                    write_layer(layer, bytemuck::cast_slice(&pixels), 16);
                }
            }
            ShadowSignal::Gpu(mean) => {
                let encoder = encoder.get_or_insert_with(copy_encoder);
                mean.copy_plane_to_layer(encoder, &texture, 0, 0);
                mean.copy_plane_to_layer(encoder, &texture, 1, 1);
            }
        }
        if !ao.is_empty() {
            match ao {
                AmbientSignal::Cpu(pixels) if ao_only => {
                    write_layer(0, bytemuck::cast_slice(pixels), 4);
                }
                AmbientSignal::Cpu(pixels) => {
                    let pixels: Vec<_> = pixels.iter().map(|&a| [a, 0.0, 0.0, 0.0]).collect();
                    write_layer(shadow_layers, bytemuck::cast_slice(&pixels), 16);
                }
                AmbientSignal::Gpu(output) => {
                    output.copy_to_layer(
                        encoder.get_or_insert_with(copy_encoder),
                        &texture,
                        shadow_layers,
                    );
                }
            }
        }
        let first_bounce_layer = shadow_layers + u32::from(!ao.is_empty());
        for (offset, signal) in [reflections, gi]
            .into_iter()
            .filter(|signal| !signal.is_empty())
            .enumerate()
        {
            let layer = first_bounce_layer + offset as u32;
            match signal {
                BounceSignal::Cpu(pixels) => write_layer(layer, bytemuck::cast_slice(pixels), 16),
                BounceSignal::Gpu(mean) => {
                    let encoder = encoder.get_or_insert_with(copy_encoder);
                    mean.copy_to_layer(encoder, &texture, layer);
                }
            }
        }
        if let Some(encoder) = encoder {
            self.queue.submit([encoder.finish()]);
        }
        lighting_source_view(&texture)
    }

    fn read_rgba(
        &self,
        textures: &[&wgpu::Texture],
        w: u32,
        h: u32,
    ) -> Result<Vec<Vec<[f32; 4]>>, RenderError> {
        let row_bytes = w * 16;
        let stride = row_bytes.div_ceil(256) * 256;
        let bytes = u64::from(stride) * u64::from(h);
        let size = wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        };
        let mut enc = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("readback"),
            });
        let mut staging = Vec::with_capacity(textures.len());
        for t in textures {
            let buf = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("staging"),
                size: bytes,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            enc.copy_texture_to_buffer(
                t.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &buf,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(stride),
                        rows_per_image: Some(h),
                    },
                },
                size,
            );
            staging.push(buf);
        }
        self.queue.submit([enc.finish()]);
        let slots: Vec<_> = staging
            .iter()
            .map(|buf| forge_render_gpu::map_read(&buf.slice(..)))
            .collect();
        for slot in &slots {
            forge_render_gpu::await_mapped(&self.device, slot)?;
        }
        staging
            .iter()
            .map(|buf| {
                let data = buf
                    .slice(..)
                    .get_mapped_range()
                    .map_err(|e| RenderError::Output(format!("GPU readback: {e}")))?;
                let mut out = Vec::with_capacity((w * h) as usize);
                for row in data.chunks_exact(stride as usize) {
                    out.extend(
                        row[..row_bytes as usize]
                            .as_chunks::<16>()
                            .0
                            .iter()
                            .map(|b| {
                                std::array::from_fn(|i| f32::from_le_bytes(b.as_chunks::<4>().0[i]))
                            }),
                    );
                }
                drop(data);
                buf.unmap();
                Ok(out)
            })
            .collect()
    }

    /// Uploads each bitmap as an `Rgba32Float` texture, the way the path tracer does
    /// (REALTIME.md §2.8, RENDER.md R20.1b, R21.3).
    fn bitmap_views(
        &self,
        resources: &[std::sync::Arc<dyn std::any::Any + Send + Sync>],
    ) -> Result<Vec<wgpu::TextureView>, RenderError> {
        resources
            .iter()
            .map(|r| {
                let img = r.downcast_ref::<Image>().ok_or_else(|| {
                    RenderError::Unsupported("a bound resource is not an image".into())
                })?;
                let size = wgpu::Extent3d {
                    width: img.width,
                    height: img.height,
                    depth_or_array_layers: 1,
                };
                let tex = self.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("bitmap"),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba32Float,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                });
                self.queue.write_texture(
                    tex.as_image_copy(),
                    bytemuck::cast_slice(&img.data),
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(img.width * 16),
                        rows_per_image: Some(img.height),
                    },
                    size,
                );
                Ok(tex.create_view(&Default::default()))
            })
            .collect()
    }

    fn targets(&self, w: u32, h: u32) -> Targets {
        let make = |label: &str, format: wgpu::TextureFormat| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            })
        };
        let mut g = Vec::new();
        let mut g_views = Vec::new();
        for i in 0..2 {
            let t = make(&format!("g{i}"), wgpu::TextureFormat::Rgba32Float);
            g_views.push(t.create_view(&Default::default()));
            g.push(t);
        }
        let depth = make("depth", wgpu::TextureFormat::Depth32Float);
        let depth_view = depth.create_view(&Default::default());
        let beauty = make("beauty", wgpu::TextureFormat::Rgba32Float);
        let beauty_view = beauty.create_view(&Default::default());
        let beauty_ssr = make("beauty_ssr", wgpu::TextureFormat::Rgba32Float);
        let beauty_ssr_view = beauty_ssr.create_view(&Default::default());
        let shadow = make("shadow", wgpu::TextureFormat::Rgba32Float);
        let shadow_view = shadow.create_view(&Default::default());
        let mut split = Vec::new();
        let mut split_views = Vec::new();
        for name in ["diffuse", "specular"] {
            let t = make(name, wgpu::TextureFormat::Rgba32Float);
            split_views.push(t.create_view(&Default::default()));
            split.push(t);
        }
        let albedo = make("albedo", wgpu::TextureFormat::Rgba32Float);
        let albedo_view = albedo.create_view(&Default::default());
        Targets {
            g,
            g_views,
            _depth: depth,
            depth_view,
            beauty,
            beauty_view,
            beauty_ssr,
            beauty_ssr_view,
            shadow,
            shadow_view,
            split,
            split_views,
            albedo,
            albedo_view,
        }
    }
}

/// The frame uniform: one scalar in each row's `x` (R21.5).
fn frame_bytes(values: &[f32; frame::SLOTS]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(frame::SLOTS * 16);
    for v in values {
        bytes.extend_from_slice(&v.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 12]);
    }
    bytes
}

fn m4_slots(values: &mut [f32; frame::SLOTS], base: usize, m: &Mat4) {
    let c = m.to_cols_array();
    values[base..base + 16].copy_from_slice(&c);
}

/// The frame uniform base for this render (camera, background, environment, counts).
fn frame_base(
    snapshot: &Snapshot,
    settings: &RenderSettings,
    packed: &Packed,
    shadow_count: usize,
) -> [f32; frame::SLOTS] {
    use frame as f;
    let mut v = [0.0f32; f::SLOTS];
    let (w, h) = (settings.width, settings.height);
    let [rx0, ry0, rx1, ry1] = settings.region.unwrap_or([0, 0, w, h]);
    v[f::W] = w as f32;
    v[f::H] = h as f32;
    v[f::RX0] = rx0 as f32;
    v[f::RY0] = ry0 as f32;
    v[f::RX1] = rx1 as f32;
    v[f::RY1] = ry1 as f32;
    let scale = packed.scale.max(1e-6);
    v[f::SCALE] = scale as f32;
    v[f::LIGHT_COUNT] = packed.light_count as f32;
    v[f::SHADOW_COUNT] = shadow_count as f32;
    v[f::TILE_PX] = TILE_PX as f32;
    v[f::ATLAS_X] = ATLAS_X as f32;
    v[f::ATLAS_Y] = ATLAS_Y as f32;
    let (kind, focal, sensor, off, ortho) = match snapshot.camera.projection {
        Projection::Perspective {
            focal_mm,
            sensor_mm,
            film_offset,
        } => (0.0, focal_mm, sensor_mm, film_offset, 0.0),
        Projection::Orthographic { width } => (1.0, 0.0, 0.0, [0.0; 2], width),
    };
    v[f::PROJ_KIND] = kind;
    v[f::FOCAL] = focal as f32;
    v[f::SENSOR] = sensor as f32;
    v[f::FILM_OFF_X] = off[0] as f32;
    v[f::FILM_OFF_Y] = off[1] as f32;
    v[f::ORTHO_W] = ortho as f32;
    v[f::NEAR] = (1e-4 * scale) as f32;
    v[f::FAR] = (100.0 * scale) as f32;
    let cam32 = Mat4::from_cols_array(&snapshot.camera.transform.map(|x| x as f32));
    m4_slots(&mut v, f::CAM, &cam32);
    m4_slots(&mut v, f::VIEW, &cam32.inverse());
    let eye = snapshot.camera.position();
    v[f::CAM_POS] = eye.x as f32;
    v[f::CAM_POS + 1] = eye.y as f32;
    v[f::CAM_POS + 2] = eye.z as f32;
    match snapshot.environment.background {
        Background::Color(c) => {
            v[f::BG_KIND] = 0.0;
            v[f::BG_X] = c[0] as f32;
            v[f::BG_Y] = c[1] as f32;
            v[f::BG_Z] = c[2] as f32;
        }
        Background::Environment => v[f::BG_KIND] = 1.0,
    }
    match &snapshot.environment.lighting {
        Lighting::None => {}
        Lighting::Constant { color, intensity } => {
            v[f::LIGHTING_KIND] = 1.0;
            v[f::LIGHTING_INTENSITY] = *intensity as f32;
            v[f::CONST] = color[0] as f32;
            v[f::CONST + 1] = color[1] as f32;
            v[f::CONST + 2] = color[2] as f32;
        }
        Lighting::Sky {
            zenith,
            horizon,
            ground,
            intensity,
        } => {
            v[f::LIGHTING_KIND] = 2.0;
            v[f::LIGHTING_INTENSITY] = *intensity as f32;
            for (k, c) in [zenith, horizon, ground].iter().enumerate() {
                let base = f::SKY_ZEN + k * 3;
                v[base] = c[0] as f32;
                v[base + 1] = c[1] as f32;
                v[base + 2] = c[2] as f32;
            }
        }
        Lighting::Image {
            image,
            rotation,
            intensity,
        } => {
            v[f::LIGHTING_KIND] = 3.0;
            v[f::LIGHTING_INTENSITY] = *intensity as f32;
            v[f::ENV_PRESENT] = 1.0;
            v[f::ENV_ROT] = *rotation as f32;
            v[f::ENV_W] = image.width as f32;
            v[f::ENV_H] = image.height as f32;
        }
    }
    v[f::EPS] = (scale * 1e-6) as f32;
    // R22: the post toggles the lighting and reflection passes read (the jitter is added per
    // TAA subframe by `render_with`).
    let post = settings.post;
    v[f::SSAO_ON] = if post.ssao { 1.0 } else { 0.0 };
    v[f::SSAO_RADIUS] = post.ssao_radius as f32;
    v[f::SSAO_STRENGTH] = post.ssao_strength as f32;
    v[f::SSR_ON] = if post.ssr { 1.0 } else { 0.0 };
    v[f::SSR_STEPS] = post.ssr_steps as f32;
    v
}

/// The passes this engine registers, in order (R21.1).
fn frame_pass_graph(
    shadow_count: usize,
    split: bool,
    albedo: bool,
    ssr: bool,
    rt_ao: bool,
    rt_shadows: bool,
) -> FrameGraph {
    let mut g = FrameGraph::new();
    g.input("tris");
    let names: Vec<String> = (0..shadow_count).map(|i| format!("shadow:{i}")).collect();
    for name in &names {
        g.add(name, &["tris"], &[name.as_str()]);
    }
    g.add("gbuffer", &["tris"], &["g0", "g1", "depth"]);
    let mut reads = vec!["g0", "g1", "depth"];
    reads.extend(names.iter().map(|s| s.as_str()));
    if rt_ao {
        g.add("ray_ao", &["g0", "g1", "tris"], &["ao_mask"]);
        reads.push("ao_mask");
    }
    if rt_shadows {
        g.add("ray_shadows", &["g0", "g1", "tris"], &["ray_direct"]);
        reads.push("ray_direct");
    }
    g.add("lighting", &reads, &["beauty", "shadow"]);
    if ssr {
        // R22.3: the reflections read the lit beauty and write its own target
        g.add("ssr", &["beauty", "g0", "g1"], &["beauty_ssr"]);
    }
    if split {
        g.add("split", &reads, &["diffuse", "specular"]);
    }
    if albedo {
        g.add("albedo", &["g0", "g1"], &["albedo"]);
    }
    g
}

fn storage_entry(binding: u32, read_only: bool) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn texture_entry(binding: u32, depth: bool) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: if depth {
                wgpu::TextureSampleType::Depth
            } else {
                // every colour target is Rgba32Float, which is not filterable
                wgpu::TextureSampleType::Float { filterable: false }
            },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn lighting_source_view(texture: &wgpu::Texture) -> wgpu::TextureView {
    texture.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        ..Default::default()
    })
}

fn sampler_entry(binding: u32, comparison: bool) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(if comparison {
            wgpu::SamplerBindingType::Comparison
        } else {
            wgpu::SamplerBindingType::NonFiltering
        }),
        count: None,
    }
}

impl RenderEngine for RtEngine {
    fn id(&self) -> &str {
        "forge.render.rt"
    }

    fn render(
        &self,
        snapshot: &Snapshot,
        settings: &RenderSettings,
        control: &Control,
    ) -> Result<RenderOutput, RenderError> {
        self.render_with_backend(snapshot, settings, control)
            .map(|(output, _)| output)
    }
}

impl RtEngine {
    /// Render and report the ray backend that supplied the applied hybrid signals.
    /// Raster-only frames (including fallbacks) report `None`. With TAA, every
    /// subframe must use the same ray backend for it to be reported.
    pub fn render_with_backend(
        &self,
        snapshot: &Snapshot,
        settings: &RenderSettings,
        control: &Control,
    ) -> Result<(RenderOutput, Option<BackendKind>), RenderError> {
        self.render_frame(snapshot, settings, control, &mut None)
    }

    /// Run the ordinary frame with synchronized phase boundaries for benchmarking.
    /// Use an otherwise idle device; timings are wall times, not GPU timestamps.
    pub fn render_profiled(
        &self,
        snapshot: &Snapshot,
        settings: &RenderSettings,
        control: &Control,
    ) -> Result<(RenderOutput, Option<BackendKind>, Vec<PassTiming>), RenderError> {
        wait_for_gpu(&self.device)?;
        let mut profile = Some(Profile {
            start: Instant::now(),
            passes: Vec::new(),
        });
        let (output, backend) = self.render_frame(snapshot, settings, control, &mut profile)?;
        Ok((output, backend, profile.unwrap().passes))
    }

    fn render_frame(
        &self,
        snapshot: &Snapshot,
        settings: &RenderSettings,
        control: &Control,
        profile: &mut Option<Profile>,
    ) -> Result<(RenderOutput, Option<BackendKind>), RenderError> {
        settings.validate()?;
        if !settings.hybrid.enabled
            || !(settings.hybrid.ao
                || settings.hybrid.shadows
                || settings.hybrid.reflections
                || settings.hybrid.gi)
        {
            self.hybrid
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reset();
        }
        // R22.5: TAA averages `taa_samples` jittered subframes in linear radiance and takes
        // the display effects once, on the mean; a subframe keeps its own events.
        if settings.post.taa && settings.post.taa_samples > 1 {
            let mut sub = settings.clone();
            sub.post.taa = false;
            sub.post.bloom = false;
            sub.post.tonemap = false;
            let n = settings.post.taa_samples as usize;
            let mut acc: Option<Vec<[f32; 4]>> = None;
            let mut last: Option<RenderOutput> = None;
            let mut backend = None;
            for j in 0..n {
                if control.is_cancelled() {
                    return Err(RenderError::Cancelled);
                }
                // Pair each offset with its reflection so the pixel filter stays centered.
                let offset = crate::post::halton_jitter((j / 2 + 2) as u32);
                let jitter = if n % 2 == 1 && j == n - 1 {
                    [0.0; 2]
                } else if j % 2 == 0 {
                    offset
                } else {
                    [-offset[0], -offset[1]]
                };
                let (out, used) = self.render_with(snapshot, &sub, control, jitter, profile)?;
                if j == 0 {
                    backend = used;
                } else if backend != used {
                    backend = None;
                }
                let pixels: Vec<[f32; 4]> = out.beauty.data.as_chunks::<4>().0.to_vec();
                crate::post::accumulate(&mut acc, &pixels, n);
                last = Some(out);
                finish_phase(profile, &self.device, "taa-resolve")?;
            }
            let mut out = last.expect("at least one subframe");
            if let Some(mut mean) = acc {
                if settings.post.bloom {
                    crate::post::bloom(&mut mean, settings.width, settings.height, &settings.post);
                }
                if settings.post.tonemap {
                    crate::post::tonemap_image(&mut mean, &settings.post);
                }
                out.beauty.data = mean.iter().flat_map(|p| p.iter().copied()).collect();
            }
            finish_phase(profile, &self.device, "taa-resolve")?;
            return Ok((out, backend));
        }
        self.render_with(snapshot, settings, control, [0.0, 0.0], profile)
    }
    fn render_with(
        &self,
        snapshot: &Snapshot,
        settings: &RenderSettings,
        control: &Control,
        jitter: [f32; 2],
        profile: &mut Option<Profile>,
    ) -> Result<(RenderOutput, Option<BackendKind>), RenderError> {
        settings.validate()?;
        if settings.depth_of_field {
            snapshot.validate()?;
            return Err(RenderError::Unsupported(
                "depth of field in the raster tier (RENDER.md R21.6)".into(),
            ));
        }
        snapshot.validate_references_and_camera()?;
        let geometry = self.raster_geometry(snapshot, settings.default_light)?;
        let packed = if snapshot.instances.is_empty() {
            // The original flat packer does not prepare lighting for an empty scene.
            Packed {
                lights: vec![GpuLight::zeroed()],
                scale: geometry.scale,
                ..Packed::default()
            }
        } else {
            Packed::frame_inputs(
                snapshot,
                settings.default_light,
                geometry.scale,
                geometry.triangles,
            )?
        };
        let materials: Vec<(&ShadingGraph, &dyn TextureSampler)> = snapshot
            .materials
            .iter()
            .map(|m| (&m.graph, &*m.sampler as &dyn TextureSampler))
            .collect();
        let assembled =
            forge_render_gpu::shader::materials(&materials, crate::shader::BITMAP_GROUP)?;
        // R21.3: the lighting pass samples five textures of its own besides the bitmaps
        if assembled.resources.len() + 5
            > self.device.limits().max_sampled_textures_per_shader_stage as usize
        {
            return Err(RenderError::Unsupported(format!(
                "{} bitmaps exceed the device's sampled texture limit (RENDER.md R21.3)",
                assembled.resources.len()
            )));
        }
        let bitmap_views = self.bitmap_views(&assembled.resources)?;
        let mut source = assembled.source;
        let material_source_len = source.len();
        crate::shader::append_raster_passes(&mut source);
        let plans = shadow::plans_with_bounds(snapshot, geometry.bounds, geometry.scale)?;
        let split = settings
            .aovs
            .iter()
            .any(|a| matches!(a, Aov::Diffuse | Aov::Specular | Aov::Emission));
        let albedo = settings.aovs.contains(&Aov::Albedo);
        let rt_ao = settings.hybrid.enabled && settings.hybrid.ao;
        let rt_shadows = settings.hybrid.enabled && settings.hybrid.shadows;
        let rt_reflections = settings.hybrid.enabled && settings.hybrid.reflections;
        let rt_gi = settings.hybrid.enabled && settings.hybrid.gi;
        let graph = frame_pass_graph(
            plans.len(),
            split,
            albedo,
            settings.post.ssr,
            rt_ao,
            rt_shadows,
        );
        graph
            .validate()
            .map_err(|e| RenderError::Settings(format!("frame graph: {e}")))?;

        let device = &self.device;
        let queue = &self.queue;
        let (w, h) = (settings.width, settings.height);
        let [rx0, ry0, rx1, ry1] = settings.region.unwrap_or([0, 0, w, h]);
        let targets = self.targets(w, h);

        // shadow atlas and the per-light descriptors
        let atlas = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("shadow atlas"),
            size: wgpu::Extent3d {
                width: ATLAS_X * TILE_PX,
                height: ATLAS_Y * TILE_PX,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Depth32Float,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let atlas_view = atlas.create_view(&Default::default());
        let mut shadow_gpu: Vec<ShadowGpu> = plans.iter().map(ShadowGpu::new).collect();
        if shadow_gpu.is_empty() {
            shadow_gpu.push(ShadowGpu::zeroed());
        }
        let shadow_buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("shadows"),
            contents: bytemuck::cast_slice(&shadow_gpu),
            usage: wgpu::BufferUsages::STORAGE,
        });

        // environment image (nearest lat-long sampling, R16)
        let env_image = match &snapshot.environment.lighting {
            Lighting::Image { image, .. } => Some(image.clone()),
            _ => None,
        };
        let (env_w, env_h) = env_image
            .as_ref()
            .map(|i| (i.width.max(1), i.height.max(1)))
            .unwrap_or((1, 1));
        let env_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("environment"),
            size: wgpu::Extent3d {
                width: env_w,
                height: env_h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba32Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let env_data: Vec<f32> = match &env_image {
            Some(img) => {
                let mut d = img.data.clone();
                d.resize((env_w * env_h * 4) as usize, 1.0);
                d
            }
            None => vec![1.0; 4],
        };
        let env_bytes: Vec<u8> = env_data.iter().flat_map(|v| v.to_le_bytes()).collect();
        queue.write_texture(
            env_tex.as_image_copy(),
            &env_bytes,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(env_w * 16),
                rows_per_image: Some(env_h),
            },
            wgpu::Extent3d {
                width: env_w,
                height: env_h,
                depth_or_array_layers: 1,
            },
        );
        let env_view = env_tex.create_view(&Default::default());
        let env_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("environment"),
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });
        let shadow_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("shadow"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            compare: Some(wgpu::CompareFunction::LessEqual),
            ..Default::default()
        });

        let program =
            self.compiled_raster_program(source, bitmap_views.len(), |source, bitmap_count| {
                let errors = device.push_error_scope(wgpu::ErrorFilter::Validation);
                let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("raster"),
                    source: wgpu::ShaderSource::Wgsl(source.as_str().into()),
                });
                let geometry_layout =
                    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                        label: Some("geometry"),
                        entries: &[
                            wgpu::BindGroupLayoutEntry {
                                binding: 0,
                                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                                ty: wgpu::BindingType::Buffer {
                                    ty: wgpu::BufferBindingType::Uniform,
                                    has_dynamic_offset: false,
                                    min_binding_size: None,
                                },
                                count: None,
                            },
                            storage_entry(1, true),
                            storage_entry(2, true),
                            storage_entry(3, true),
                        ],
                    });
                let lighting_layout =
                    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                        label: Some("lighting"),
                        entries: &[
                            texture_entry(0, false),
                            texture_entry(1, false),
                            texture_entry(2, true),
                            sampler_entry(3, true),
                            texture_entry(4, false),
                            sampler_entry(5, false),
                            wgpu::BindGroupLayoutEntry {
                                ty: wgpu::BindingType::Texture {
                                    sample_type: wgpu::TextureSampleType::Float {
                                        filterable: false,
                                    },
                                    view_dimension: wgpu::TextureViewDimension::D2Array,
                                    multisampled: false,
                                },
                                ..texture_entry(6, false)
                            },
                        ],
                    });
                // R21.3: the shader-node bitmaps, one sampled texture per binding, in group 2
                let bitmap_layout =
                    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                        label: Some("bitmaps"),
                        entries: &(0..bitmap_count as u32)
                            .map(|binding| texture_entry(binding, false))
                            .collect::<Vec<_>>(),
                    });
                let pipeline_layout =
                    device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        label: Some("geometry"),
                        bind_group_layouts: &[Some(&geometry_layout)],
                        immediate_size: 0,
                    });
                let lighting_pipeline =
                    device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        label: Some("lighting"),
                        bind_group_layouts: &[
                            Some(&geometry_layout),
                            Some(&lighting_layout),
                            Some(&bitmap_layout),
                        ],
                        immediate_size: 0,
                    });
                let color_target = |format: wgpu::TextureFormat| {
                    Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })
                };
                let f = wgpu::TextureFormat::Rgba32Float;
                let gbuffer = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("gbuffer"),
                    layout: Some(&pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &module,
                        entry_point: Some("vs_gbuffer"),
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    primitive: wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::TriangleList,
                        cull_mode: None,
                        ..Default::default()
                    },
                    depth_stencil: Some(wgpu::DepthStencilState {
                        format: wgpu::TextureFormat::Depth32Float,
                        depth_write_enabled: Some(true),
                        depth_compare: Some(wgpu::CompareFunction::Less),
                        stencil: Default::default(),
                        bias: Default::default(),
                    }),
                    multisample: Default::default(),
                    fragment: Some(wgpu::FragmentState {
                        module: &module,
                        entry_point: Some("fs_gbuffer"),
                        compilation_options: Default::default(),
                        targets: &[color_target(f), color_target(f)],
                    }),
                    multiview_mask: None,
                    cache: None,
                });
                let shadow_pipeline =
                    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                        label: Some("shadow"),
                        layout: Some(&pipeline_layout),
                        vertex: wgpu::VertexState {
                            module: &module,
                            entry_point: Some("vs_shadow"),
                            compilation_options: Default::default(),
                            buffers: &[],
                        },
                        primitive: wgpu::PrimitiveState {
                            topology: wgpu::PrimitiveTopology::TriangleList,
                            cull_mode: None,
                            ..Default::default()
                        },
                        depth_stencil: Some(wgpu::DepthStencilState {
                            format: wgpu::TextureFormat::Depth32Float,
                            depth_write_enabled: Some(true),
                            depth_compare: Some(wgpu::CompareFunction::Less),
                            stencil: Default::default(),
                            bias: wgpu::DepthBiasState {
                                constant: 2,
                                slope_scale: 2.0,
                                clamp: 0.0,
                            },
                        }),
                        multisample: Default::default(),
                        fragment: None,
                        multiview_mask: None,
                        cache: None,
                    });
                let fullscreen = |label: &str, entry: &str| {
                    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                        label: Some(label),
                        layout: Some(&lighting_pipeline),
                        vertex: wgpu::VertexState {
                            module: &module,
                            entry_point: Some("vs_full"),
                            compilation_options: Default::default(),
                            buffers: &[],
                        },
                        primitive: Default::default(),
                        depth_stencil: None,
                        multisample: Default::default(),
                        fragment: Some(wgpu::FragmentState {
                            module: &module,
                            entry_point: Some(entry),
                            compilation_options: Default::default(),
                            targets: &[color_target(f), color_target(f)],
                        }),
                        multiview_mask: None,
                        cache: None,
                    })
                };
                let lighting = fullscreen("lighting", "fs_light");
                let split_pass = fullscreen("split", "fs_split");
                // R22.3: one colour target, so its own pipeline descriptor
                let ssr_pass = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("ssr"),
                    layout: Some(&lighting_pipeline),
                    vertex: wgpu::VertexState {
                        module: &module,
                        entry_point: Some("vs_full"),
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    primitive: Default::default(),
                    depth_stencil: None,
                    multisample: Default::default(),
                    fragment: Some(wgpu::FragmentState {
                        module: &module,
                        entry_point: Some("fs_ssr"),
                        compilation_options: Default::default(),
                        targets: &[color_target(f)],
                    }),
                    multiview_mask: None,
                    cache: None,
                });
                let albedo_pass = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("albedo"),
                    layout: Some(&lighting_pipeline),
                    vertex: wgpu::VertexState {
                        module: &module,
                        entry_point: Some("vs_full"),
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    primitive: Default::default(),
                    depth_stencil: None,
                    multisample: Default::default(),
                    fragment: Some(wgpu::FragmentState {
                        module: &module,
                        entry_point: Some("fs_albedo"),
                        compilation_options: Default::default(),
                        targets: &[color_target(f)],
                    }),
                    multiview_mask: None,
                    cache: None,
                });
                if let Some(e) = pollster::block_on(errors.pop()) {
                    return Err(RenderError::Settings(format!("GPU shader: {e}")));
                }

                Ok(RasterProgram {
                    source,
                    bitmap_count,
                    geometry_layout,
                    lighting_layout,
                    bitmap_layout,
                    gbuffer,
                    shadow_pipeline,
                    lighting,
                    split_pass,
                    ssr_pass,
                    albedo_pass,
                })
            })?;
        let RasterProgram {
            geometry_layout,
            lighting_layout,
            bitmap_layout,
            gbuffer,
            shadow_pipeline,
            lighting,
            split_pass,
            ssr_pass,
            albedo_pass,
            ..
        } = &*program;
        let frame_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("frame"),
            size: (frame::SLOTS * 16) as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut values = frame_base(snapshot, settings, &packed, plans.len());
        // R22.5: this subframe's subpixel jitter (0 when TAA is off)
        values[frame::JITTER_X] = jitter[0];
        values[frame::JITTER_Y] = jitter[1];
        queue.write_buffer(&frame_buf, 0, &frame_bytes(&values));
        let lights = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("lights"),
            contents: bytemuck::cast_slice(&packed.lights),
            usage: wgpu::BufferUsages::STORAGE,
        });
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("geometry"),
            layout: geometry_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: frame_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: geometry.tris.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: lights.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: shadow_buf.as_entire_binding(),
                },
            ],
        });
        let bitmap_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("bitmaps"),
            layout: bitmap_layout,
            entries: &bitmap_views
                .iter()
                .enumerate()
                .map(|(i, v)| wgpu::BindGroupEntry {
                    binding: i as u32,
                    resource: wgpu::BindingResource::TextureView(v),
                })
                .collect::<Vec<_>>(),
        });
        let lighting_bind = |source: &wgpu::TextureView| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("lighting"),
                layout: lighting_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&targets.g_views[0]),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&targets.g_views[1]),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(&atlas_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::Sampler(&shadow_sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: wgpu::BindingResource::TextureView(&env_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 5,
                        resource: wgpu::BindingResource::Sampler(&env_sampler),
                    },
                    // Lighting reads optional RT signals; SSR reads lit beauty at layer 0.
                    wgpu::BindGroupEntry {
                        binding: 6,
                        resource: wgpu::BindingResource::TextureView(source),
                    },
                ],
            })
        };

        control.emit(RenderEvent::Started {
            width: w,
            height: h,
            tiles: 1,
        });
        if profile.is_some() {
            // Submit pending texture writes so their execution is charged to setup.
            queue.submit([]);
        }
        finish_phase(profile, device, "setup")?;

        // shadow tiles: one submit per tile, since the matrix lives in the frame uniform
        let vertex_count = (packed.triangles * 3) as u32;
        for (k, plan) in plans.iter().enumerate() {
            for (t, (tile, matrix)) in plan.tiles.iter().enumerate() {
                if control.is_cancelled() {
                    return Err(RenderError::Cancelled);
                }
                values[frame::SHADOW_MAT..frame::SHADOW_MAT + 16].copy_from_slice(matrix);
                queue.write_buffer(&frame_buf, 0, &frame_bytes(&values));
                let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("shadow"),
                });
                {
                    let first = k == 0 && t == 0;
                    let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("shadow"),
                        color_attachments: &[],
                        depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                            view: &atlas_view,
                            depth_ops: Some(wgpu::Operations {
                                load: if first {
                                    wgpu::LoadOp::Clear(1.0)
                                } else {
                                    wgpu::LoadOp::Load
                                },
                                store: wgpu::StoreOp::Store,
                            }),
                            stencil_ops: None,
                        }),
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    let x = (tile % ATLAS_X) * TILE_PX;
                    let y = (tile / ATLAS_X) * TILE_PX;
                    pass.set_viewport(x as f32, y as f32, TILE_PX as f32, TILE_PX as f32, 0.0, 1.0);
                    pass.set_scissor_rect(x, y, TILE_PX, TILE_PX);
                    pass.set_pipeline(shadow_pipeline);
                    pass.set_bind_group(0, &bind, &[]);
                    pass.draw(0..vertex_count, 0..1);
                }
                queue.submit([enc.finish()]);
            }
        }
        if !plans.is_empty() {
            finish_phase(profile, device, "shadow-atlas")?;
        }

        if control.is_cancelled() {
            return Err(RenderError::Cancelled);
        }
        {
            let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("gbuffer"),
            });
            let clear = wgpu::Operations {
                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                store: wgpu::StoreOp::Store,
            };

            let attachments: Vec<Option<wgpu::RenderPassColorAttachment>> = targets
                .g_views
                .iter()
                .map(|v| {
                    Some(wgpu::RenderPassColorAttachment {
                        view: v,
                        depth_slice: None,
                        resolve_target: None,
                        ops: clear,
                    })
                })
                .collect();
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("gbuffer"),
                color_attachments: &attachments,
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &targets.depth_view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_viewport(0.0, 0.0, w as f32, h as f32, 0.0, 1.0);
            pass.set_scissor_rect(rx0, ry0, rx1 - rx0, ry1 - ry0);
            pass.set_pipeline(gbuffer);
            pass.set_bind_group(0, &bind, &[]);
            pass.draw(0..vertex_count, 0..1);
            drop(pass);
            queue.submit([enc.finish()]);
        }
        finish_phase(profile, device, "g-buffer")?;
        if control.is_cancelled() {
            return Err(RenderError::Cancelled);
        }
        let primary = OnceCell::new();
        let mut used_backend = None;
        let hybrid_view = if rt_ao || rt_shadows || rt_reflections || rt_gi {
            let mut view = self.hybrid.lock().unwrap_or_else(|e| e.into_inner());
            let signals = view
                .prepare(snapshot, settings, device, queue)
                .and_then(|()| {
                    let profiled = profile.is_some();
                    let read_time = Cell::new(None);
                    let read_primary = || {
                        let g = if let Some(g) = primary.get() {
                            g
                        } else {
                            let start = profiled.then(Instant::now);
                            let g = self.read_rgba(&[&targets.g[0], &targets.g[1]], w, h)?;
                            read_time.set(start.map(|start| start.elapsed()));
                            primary.get_or_init(|| g)
                        };
                        Ok([g[0].as_slice(), g[1].as_slice()])
                    };
                    let mut finish_effect = |name| {
                        if let Some(elapsed) = read_time.take()
                            && let Some(profile) = profile.as_mut()
                        {
                            profile.record("hybrid-primary", elapsed);
                            profile.start += elapsed;
                        }
                        finish_phase(profile, device, name)
                    };
                    let input = PrimarySource {
                        jitter,
                        epsilon: packed.scale.max(1e-6) * 1e-6,
                        pixels: PrimaryPixels::Lazy(&read_primary),
                    };
                    let primary_gpu = AmbientGpu {
                        device,
                        queue,
                        textures: [&targets.g_views[0], &targets.g_views[1]],
                    };
                    let material_gpu = MaterialGpu {
                        primary: primary_gpu,
                        materials: &program.source[..material_source_len],
                        bitmaps: &bitmap_views,
                    };
                    let shadows = if rt_shadows {
                        let result = view.direct_shadows(
                            snapshot,
                            settings,
                            input,
                            control,
                            Some(material_gpu),
                        )?;
                        finish_effect("rt-shadows")?;
                        result
                    } else {
                        ShadowSignal::Cpu(Vec::new())
                    };
                    let reflections = if rt_reflections {
                        let result = view.reflections(
                            snapshot,
                            settings,
                            input,
                            control,
                            Some(material_gpu),
                        )?;
                        finish_effect("rt-reflections")?;
                        result
                    } else {
                        BounceSignal::Cpu(Vec::new())
                    };
                    let gi = if rt_gi {
                        let result =
                            view.diffuse(snapshot, settings, input, control, Some(material_gpu))?;
                        finish_effect("rt-gi")?;
                        result
                    } else {
                        BounceSignal::Cpu(Vec::new())
                    };
                    let ao = if rt_ao {
                        let format =
                            if shadows.is_empty() && reflections.is_empty() && gi.is_empty() {
                                wgpu::TextureFormat::R32Float
                            } else {
                                wgpu::TextureFormat::Rgba32Float
                            };
                        let result = view.ambient_visibility(
                            settings,
                            input,
                            control,
                            Some(primary_gpu),
                            format,
                        )?;
                        finish_effect("rt-ao")?;
                        result
                    } else {
                        AmbientSignal::Cpu(Vec::new())
                    };
                    Ok((shadows, ao, reflections, gi))
                });
            match signals {
                Ok((shadows, ao, reflections, gi))
                    if !shadows.is_empty()
                        || !ao.is_empty()
                        || !reflections.is_empty()
                        || !gi.is_empty() =>
                {
                    used_backend = view.backend_kind();
                    values[frame::RT_AO_ON] = u32::from(!ao.is_empty()) as f32;
                    values[frame::RT_SHADOWS_ON] = u32::from(!shadows.is_empty()) as f32;
                    values[frame::RT_REFLECTIONS_ON] = u32::from(!reflections.is_empty()) as f32;
                    values[frame::RT_GI_ON] = u32::from(!gi.is_empty()) as f32;
                    queue.write_buffer(&frame_buf, 0, &frame_bytes(&values));
                    let texture = self.upload_hybrid(w, h, &shadows, &ao, &reflections, &gi);
                    if profile.is_some()
                        && !matches!(shadows, ShadowSignal::Gpu(_))
                        && !matches!(ao, AmbientSignal::Gpu(_))
                        && ![&reflections, &gi]
                            .into_iter()
                            .any(|signal| matches!(signal, BounceSignal::Gpu(_)))
                    {
                        queue.submit([]);
                    }
                    finish_phase(profile, device, "hybrid-upload")?;
                    Some(texture)
                }
                Ok(_) => None,
                Err(RenderError::Unsupported(_)) => {
                    view.reset();
                    None
                }
                Err(e) => return Err(e),
            }
        } else {
            None
        };
        let placeholder = lighting_source_view(&targets.g[0]);
        let lit_bind = lighting_bind(hybrid_view.as_ref().unwrap_or(&placeholder));
        let run_full =
            |label: &str, pipeline: &wgpu::RenderPipeline, views: &[&wgpu::TextureView]| {
                let mut enc = device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some(label) });
                let attachments: Vec<Option<wgpu::RenderPassColorAttachment>> = views
                    .iter()
                    .map(|v| {
                        Some(wgpu::RenderPassColorAttachment {
                            view: v,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                                store: wgpu::StoreOp::Store,
                            },
                        })
                    })
                    .collect();
                let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some(label),
                    color_attachments: &attachments,
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_viewport(0.0, 0.0, w as f32, h as f32, 0.0, 1.0);
                pass.set_scissor_rect(rx0, ry0, rx1 - rx0, ry1 - ry0);
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, &bind, &[]);
                pass.set_bind_group(1, &lit_bind, &[]);
                pass.set_bind_group(2, &bitmap_bind, &[]);
                pass.draw(0..3, 0..1);
                drop(pass);
                queue.submit([enc.finish()]);
            };
        run_full(
            "lighting",
            lighting,
            &[&targets.beauty_view, &targets.shadow_view],
        );
        finish_phase(profile, device, "lighting")?;
        // R22.3: screen-space reflections, reading the lit beauty into their own target
        let beauty_target = if settings.post.ssr && values[frame::RT_REFLECTIONS_ON] == 0.0 {
            if control.is_cancelled() {
                return Err(RenderError::Cancelled);
            }
            let ssr_bind = lighting_bind(&lighting_source_view(&targets.beauty));
            let mut enc = device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("ssr") });
            {
                let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("ssr"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &targets.beauty_ssr_view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_viewport(0.0, 0.0, w as f32, h as f32, 0.0, 1.0);
                pass.set_scissor_rect(rx0, ry0, rx1 - rx0, ry1 - ry0);
                pass.set_pipeline(ssr_pass);
                pass.set_bind_group(0, &bind, &[]);
                pass.set_bind_group(1, &ssr_bind, &[]);
                pass.set_bind_group(2, &bitmap_bind, &[]);
                pass.draw(0..3, 0..1);
            }
            queue.submit([enc.finish()]);
            finish_phase(profile, device, "ssr")?;
            &targets.beauty_ssr
        } else {
            &targets.beauty
        };
        if split {
            if control.is_cancelled() {
                return Err(RenderError::Cancelled);
            }
            run_full(
                "split",
                split_pass,
                &[&targets.split_views[0], &targets.split_views[1]],
            );
            finish_phase(profile, device, "split")?;
        }
        if albedo {
            if control.is_cancelled() {
                return Err(RenderError::Cancelled);
            }
            run_full("albedo", albedo_pass, &[&targets.albedo_view]);
            finish_phase(profile, device, "albedo")?;
        }

        use OutputAttachment::*;
        let primary = primary.into_inner();
        let order = output_attachments(&settings.aovs, primary.is_some());
        let textures: Vec<_> = order
            .iter()
            .map(|attachment| match attachment {
                Beauty => beauty_target,
                Shadow => &targets.shadow,
                G0 => &targets.g[0],
                G1 => &targets.g[1],
                Diffuse => &targets.split[0],
                Specular => &targets.split[1],
                Albedo => &targets.albedo,
            })
            .collect();
        let mut pixels: [_; Albedo as usize + 1] = std::array::from_fn(|_| None);
        for (attachment, data) in order.into_iter().zip(self.read_rgba(&textures, w, h)?) {
            pixels[attachment as usize] = Some(data);
        }
        if let Some(primary) = primary {
            for (attachment, data) in [G0, G1].into_iter().zip(primary) {
                pixels[attachment as usize] = Some(data);
            }
        }
        let mut beauty_px = pixels[Beauty as usize].take().expect("beauty readback");
        let pixel = |attachment: OutputAttachment, i: usize| {
            pixels[attachment as usize].as_ref().expect("AOV readback")[i]
        };
        let mut aov_imgs: BTreeMap<Aov, Image> = settings
            .aovs
            .iter()
            .map(|a| (*a, Image::new(w, h, AlphaMode::Straight)))
            .collect();
        let eye = snapshot.camera.position();
        if !aov_imgs.is_empty() {
            for (i, &b) in beauty_px.iter().enumerate() {
                let (x, y) = (i as u32 % w, i as u32 / w);
                let g0 = pixels[G0 as usize].as_ref().map_or([0.0; 4], |g| g[i]);
                let hit = g0[3] > 0.5;
                let alpha = if hit { 1.0 } else { 0.0 };
                let p = [g0[0], g0[1], g0[2]];
                for (a, img) in aov_imgs.iter_mut() {
                    let v = match a {
                        Aov::Depth => {
                            let d = if hit {
                                (DVec3::new(p[0] as f64, p[1] as f64, p[2] as f64) - eye).length()
                            } else {
                                0.0
                            };
                            [d as f32, d as f32, d as f32, alpha]
                        }
                        Aov::Normal => {
                            let n = pixel(G1, i);
                            [n[0], n[1], n[2], alpha]
                        }
                        Aov::Albedo => pixel(Albedo, i),
                        Aov::Position => [p[0], p[1], p[2], alpha],
                        Aov::ObjectId => {
                            // g1.w is the triangle index + 1 (R21.3)
                            let id = if hit {
                                geometry.object_ids[pixel(G1, i)[3] as usize - 1] + 1.0
                            } else {
                                0.0
                            };
                            [id, id, id, alpha]
                        }
                        Aov::MaterialId => {
                            let id = g0[3];
                            [id, id, id, alpha]
                        }
                        Aov::Shadow => [pixel(Shadow, i)[0], 1.0, 1.0, alpha],
                        Aov::Diffuse => pixel(Diffuse, i),
                        Aov::Specular => pixel(Specular, i),
                        Aov::Emission => {
                            let d = pixel(Diffuse, i);
                            let s = pixel(Specular, i);
                            [
                                (b[0] - d[0] - s[0]).max(0.0),
                                (b[1] - d[1] - s[1]).max(0.0),
                                (b[2] - d[2] - s[2]).max(0.0),
                                alpha,
                            ]
                        }
                    };
                    img.set_pixel(x, y, v);
                }
            }
        }
        // R22.4/R22.6: apply post to beauty only, after deriving the linear AOVs.
        if settings.post.bloom {
            crate::post::bloom(&mut beauty_px, w, h, &settings.post);
        }
        if settings.post.tonemap {
            crate::post::tonemap_image(&mut beauty_px, &settings.post);
        }
        control.emit_with(|| RenderEvent::Tile {
            x: rx0,
            y: ry0,
            width: rx1 - rx0,
            height: ry1 - ry0,
            rgba: (ry0..ry1)
                .flat_map(|y| &beauty_px[(y * w + rx0) as usize..(y * w + rx1) as usize])
                .flatten()
                .copied()
                .collect(),
        });
        control.emit(RenderEvent::Progress { done: 1, total: 1 });
        control.emit(RenderEvent::Finished);
        let result = (
            RenderOutput {
                width: w,
                height: h,
                beauty: Image {
                    width: w,
                    height: h,
                    data: beauty_px.into_flattened(),
                    alpha: AlphaMode::Premultiplied,
                },
                aovs: aov_imgs,
                stats: RenderStats {
                    triangles: packed.triangles,
                    instances: packed.instances,
                    tiles: 1,
                    samples: (rx1 - rx0) as u64 * (ry1 - ry0) as u64,
                    ignored_channels: forge_render_cpu::ignored_channels(snapshot),
                },
            },
            used_backend,
        );
        finish_phase(profile, device, "output")?;
        Ok(result)
    }
}
