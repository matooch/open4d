//! Tier 2 ray-traced effects and per-view history (RENDER.md R24).

use std::collections::BTreeMap;
use std::sync::Arc;

use forge_render_api::{Control, RenderError, RenderSettings, Snapshot};
use forge_render_cpu::lights;
use forge_render_cpu::sampling::{Rng, cosine_hemisphere, lum, power_heuristic, to_world};
use forge_render_cpu::scene::{Hit, HitGeom, Scene};
use forge_render_cpu::surface::Surface;
use glam::DVec3;

use crate::ray::{self, BackendKind, DeviceQueries, Ray, RtBackend};
use ambient::{AmbientFrame, AmbientProgram};
use ambient_history::{AmbientHistory, AmbientHistoryFrame, AmbientHistoryProgram, AmbientOutput};
use bounce_spatial::{AmbientSpatialProgram, BounceSpatialProgram};
use diffuse_history::{DiffuseHistory, DiffuseHistoryProgram};
use direct_shadow::{DirectShadowBindings, DirectShadowFrame, DirectShadowProgram, read_encoded};
use reflection::{BounceEntry, ReflectionBindings, ReflectionInput, ReflectionProgram};

const SHADOW_RAYS: usize = 8;
const BOUNCE_RAYS: usize = 8;
// At most 512 KiB each for ray input and hit output, well within supported
// storage binding and compute dispatch limits.
const PIXELS_PER_BATCH: usize = 2048;

#[derive(Default)]
pub(crate) struct HybridView {
    backend: Option<(BackendKind, Box<dyn DeviceQueries>)>,
    ambient_program: Option<AmbientProgram>,
    ambient_spatial: Option<AmbientSpatialProgram>,
    ambient_history: Option<AmbientHistoryProgram>,
    shadow_program: Option<MaterialProgram<DirectShadowProgram>>,
    reflection_program: Option<MaterialProgram<ReflectionProgram>>,
    diffuse_program: Option<MaterialProgram<ReflectionProgram>>,
    bounce_spatial: Option<BounceSpatialProgram>,
    bounce_history: Option<DiffuseHistoryProgram>,
    attributes: Option<wgpu::Buffer>,
    scene: Option<Snapshot>,
    geometry: Option<PrimaryGeometry>,
    settings: Option<RenderSettings>,
    // Each raster TAA jitter has different primary visibility.
    ao: BTreeMap<[u32; 2], AmbientState>,
    shadows: BTreeMap<[u32; 2], SignalHistory<[f32; 8]>>,
    reflections: BTreeMap<[u32; 2], BounceHistory>,
    gi: BTreeMap<[u32; 2], BounceHistory>,
}

#[derive(Clone, Copy)]
pub(crate) enum Bounce {
    Reflection,
    Diffuse,
}

impl Bounce {
    fn sample(self, p: &PrimarySurface, sample: usize, rng: &mut Rng) -> Option<(DVec3, DVec3)> {
        match self {
            Self::Reflection => p.surface.sample_specular(p.normal, p.view, rng),
            Self::Diffuse if p.normal.dot(p.view) > 0.0 => {
                let weight = p.surface.albedo * (DVec3::ONE - p.surface.trans);
                (weight != DVec3::ZERO).then(|| {
                    let (r, phi) = rng.f2();
                    let uv = (
                        ((sample / 4) as f64 + r) / 2.0,
                        ((sample % 4) as f64 + phi) / 4.0,
                    );
                    (to_world(p.normal, cosine_hemisphere(uv)), weight)
                })
            }
            Self::Diffuse => None,
        }
    }

    fn miss(self, snapshot: &Snapshot, direction: DVec3) -> DVec3 {
        match self {
            Self::Reflection => lights::env_radiance(&snapshot.environment.lighting, direction),
            Self::Diffuse => DVec3::ZERO,
        }
    }
}

#[derive(Default)]
struct History<T> {
    frames: u32,
    mean: Vec<T>,
}

type BounceHistory = SignalHistory<[f32; 4]>;
pub(crate) type BounceSignal = HybridSignal<[f32; 4]>;
pub(crate) type ShadowSignal = HybridSignal<[f32; 8]>;
pub(crate) type AmbientSignal = HybridSignal<f32, AmbientOutput>;

enum AmbientState {
    Cpu(History<f32>),
    Gpu {
        mean: AmbientHistory,
        device: wgpu::Device,
        queue: wgpu::Queue,
    },
}

impl Default for AmbientState {
    fn default() -> Self {
        Self::Cpu(History::default())
    }
}

impl AmbientState {
    fn frames(&self) -> u32 {
        match self {
            Self::Cpu(history) => history.frames,
            Self::Gpu { mean, .. } => mean.frames,
        }
    }
}

enum SignalHistory<T> {
    Cpu(History<T>),
    Gpu {
        mean: DiffuseHistory,
        device: wgpu::Device,
        queue: wgpu::Queue,
    },
}

impl<T: Default> Default for SignalHistory<T> {
    fn default() -> Self {
        Self::Cpu(History::default())
    }
}

impl<T> SignalHistory<T> {
    fn frames(&self) -> u32 {
        match self {
            Self::Cpu(history) => history.frames,
            Self::Gpu { mean, .. } => mean.frames(),
        }
    }
}

pub(crate) enum HybridSignal<T, G = DiffuseHistory> {
    Cpu(Vec<T>),
    Gpu(G),
}

impl<T, G> HybridSignal<T, G> {
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Cpu(pixels) if pixels.is_empty())
    }
}

#[derive(Clone, Copy)]
pub(crate) struct PrimaryInput<'a> {
    pub positions: &'a [[f32; 4]],
    pub normals: &'a [[f32; 4]],
    pub jitter: [f32; 2],
    pub epsilon: f64,
}

/// Metadata is available before the first CPU consumer requests either plane.
#[derive(Clone, Copy)]
pub(crate) struct PrimarySource<'a> {
    pub jitter: [f32; 2],
    pub epsilon: f64,
    pub pixels: PrimaryPixels<'a>,
}

type Plane = [[f32; 4]];

#[derive(Clone, Copy)]
pub(crate) enum PrimaryPixels<'a> {
    #[cfg(test)]
    Borrowed([&'a Plane; 2]),
    Lazy(&'a dyn Fn() -> Result<[&'a Plane; 2], RenderError>),
}

impl<'a> PrimarySource<'a> {
    fn read(self) -> Result<PrimaryInput<'a>, RenderError> {
        let [positions, normals] = match self.pixels {
            #[cfg(test)]
            PrimaryPixels::Borrowed(planes) => planes,
            PrimaryPixels::Lazy(read) => read()?,
        };
        Ok(PrimaryInput {
            positions,
            normals,
            jitter: self.jitter,
            epsilon: self.epsilon,
        })
    }
}

#[cfg(test)]
impl<'a> From<PrimaryInput<'a>> for PrimarySource<'a> {
    fn from(input: PrimaryInput<'a>) -> Self {
        Self {
            jitter: input.jitter,
            epsilon: input.epsilon,
            pixels: PrimaryPixels::Borrowed([input.positions, input.normals]),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct AmbientGpu<'a> {
    pub device: &'a wgpu::Device,
    pub queue: &'a wgpu::Queue,
    pub textures: [&'a wgpu::TextureView; 2],
}

#[derive(Clone, Copy)]
pub(crate) struct MaterialGpu<'a> {
    pub primary: AmbientGpu<'a>,
    pub materials: &'a str,
    pub bitmaps: &'a [wgpu::TextureView],
}

struct MaterialProgram<P> {
    kind: BackendKind,
    materials: String,
    bitmap_count: usize,
    program: P,
}

impl<P> MaterialProgram<P> {
    fn get<'a>(
        cache: &'a mut Option<Self>,
        kind: BackendKind,
        gpu: MaterialGpu<'_>,
        compile: impl FnOnce(&str) -> P,
    ) -> &'a P {
        if cache.as_ref().is_none_or(|cached| {
            cached.kind != kind
                || cached.materials != gpu.materials
                || cached.bitmap_count != gpu.bitmaps.len()
        }) {
            // Only move the declarations. Both passes bind the same resource table.
            let group = crate::shader::BITMAP_GROUP;
            let source = gpu
                .materials
                .replace(&format!("@group({group}) @binding("), "@group(1) @binding(");
            *cache = Some(Self {
                kind,
                materials: gpu.materials.to_owned(),
                bitmap_count: gpu.bitmaps.len(),
                program: compile(&source),
            });
        }
        &cache.as_ref().expect("compiled material program").program
    }
}

fn resident_attributes<'a>(
    cache: &'a mut Option<wgpu::Buffer>,
    device: &wgpu::Device,
    snapshot: &Snapshot,
    geometry: &Scene,
) -> Result<&'a wgpu::Buffer, RenderError> {
    if cache.is_none() {
        *cache = Some(crate::path_trace::attributes(device, snapshot, geometry)?);
    }
    Ok(cache.as_ref().expect("uploaded attributes"))
}

impl HybridView {
    pub fn backend_kind(&self) -> Option<BackendKind> {
        self.backend.as_ref().map(|(kind, _)| *kind)
    }

    pub fn reset(&mut self) {
        self.ao.clear();
        self.shadows.clear();
        self.reflections.clear();
        self.gi.clear();
    }

    pub fn prepare(
        &mut self,
        snapshot: &Snapshot,
        settings: &RenderSettings,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> Result<(), RenderError> {
        if self.backend.is_none() {
            self.backend = Some(ray::on_device(device.clone(), queue.clone())?);
        }
        let same_geometry = self.scene.as_ref().is_some_and(|old| {
            old.meshes == snapshot.meshes && old.instances == snapshot.instances
        });
        if !same_geometry {
            self.backend
                .as_mut()
                .expect("initialized ray backend")
                .1
                .update_scene(snapshot)?;
            self.geometry = None;
            self.attributes = None;
        }
        let same_scene = same_geometry
            && self.scene.as_ref().is_some_and(|old| {
                old.camera == snapshot.camera
                    && old.lights == snapshot.lights
                    && old.environment == snapshot.environment
                    && old.materials.len() == snapshot.materials.len()
                    && old
                        .materials
                        .iter()
                        .zip(&snapshot.materials)
                        .all(|(a, b)| a.graph == b.graph && Arc::ptr_eq(&a.sampler, &b.sampler))
            });
        if !same_scene || self.settings.as_ref() != Some(settings) {
            self.reset();
            self.settings = Some(settings.clone());
        }
        if !same_scene {
            self.scene = Some(snapshot.clone());
        }
        Ok(())
    }

    pub fn ambient_visibility<'a>(
        &mut self,
        settings: &RenderSettings,
        input: impl Into<PrimarySource<'a>>,
        control: &Control,
        gpu: Option<AmbientGpu<'_>>,
        format: wgpu::TextureFormat,
    ) -> Result<AmbientSignal, RenderError> {
        let radius = settings.hybrid.ao_radius;
        if radius == 0.0 || settings.post.ssao_strength == 0.0 {
            return Ok(AmbientSignal::Cpu(vec![
                1.0;
                settings.width as usize
                    * settings.height as usize
            ]));
        }
        let input = input.into();
        if control.is_cancelled() {
            return Err(RenderError::Cancelled);
        }
        let (kind, backend) = self.backend.as_ref().expect("prepared ray backend");
        let history = self.ao.entry(input.jitter.map(f32::to_bits)).or_default();
        let film = [settings.width, settings.height];
        let strength = settings.post.ssao_strength as f32;
        let limit = radius * 0.15;
        if !matches!(history, AmbientState::Cpu(cpu) if cpu.frames != 0)
            && let Some(gpu) = gpu
            && let Some(scene) = backend.inline_scene()
            && settings.width.max(settings.height).div_ceil(8)
                <= gpu.device.limits().max_compute_workgroups_per_dimension
        {
            let mut encoder = gpu.device.create_command_encoder(&Default::default());
            let pending = (|| {
                let raw = self
                    .ambient_program
                    .get_or_insert_with(|| AmbientProgram::new(gpu.device, *kind))
                    .encode(
                        gpu.device,
                        &mut encoder,
                        scene,
                        gpu.textures,
                        settings,
                        AmbientFrame::new(settings, history.frames(), input.epsilon),
                    )?;
                let filtered = self
                    .ambient_spatial
                    .get_or_insert_with(|| AmbientSpatialProgram::new(gpu.device))
                    .encode(gpu.device, &mut encoder, gpu.textures, &raw, film, limit);
                let previous = match history {
                    AmbientState::Cpu(_) => None,
                    AmbientState::Gpu { mean, .. } => Some(&*mean),
                };
                self.ambient_history
                    .get_or_insert_with(|| AmbientHistoryProgram::new(gpu.device))
                    .encode(
                        gpu.device,
                        &mut encoder,
                        &filtered,
                        previous,
                        AmbientHistoryFrame {
                            film,
                            strength,
                            format,
                        },
                    )
            })();
            match pending {
                Ok((mean, output)) => {
                    if control.is_cancelled() {
                        return Err(RenderError::Cancelled);
                    }
                    gpu.queue.submit([encoder.finish()]);
                    *history = AmbientState::Gpu {
                        mean,
                        device: gpu.device.clone(),
                        queue: gpu.queue.clone(),
                    };
                    return Ok(AmbientSignal::Gpu(output));
                }
                Err(RenderError::Unsupported(_)) => {}
                Err(err) => return Err(err),
            }
        }
        let input = input.read()?;
        let visibility =
            raw_ambient_visibility(&**backend, settings, input, history.frames(), control)?;
        if control.is_cancelled() {
            return Err(RenderError::Cancelled);
        }
        let filtered = spatial_filter(settings.width as usize, &input, &visibility, limit);
        let restored = match history {
            AmbientState::Gpu {
                mean,
                device,
                queue,
            } => Some(History {
                frames: mean.frames,
                mean: mean.read_mean(device, queue)?,
            }),
            AmbientState::Cpu(_) => None,
        };
        if control.is_cancelled() {
            return Err(RenderError::Cancelled);
        }
        if let Some(restored) = restored {
            *history = AmbientState::Cpu(restored);
        }
        let AmbientState::Cpu(history) = history else {
            unreachable!("ambient fallback restored the CPU history");
        };
        history.accumulate(filtered);
        Ok(AmbientSignal::Cpu(
            history
                .mean
                .iter()
                .map(|open| 1.0 - (1.0 - open) * strength)
                .collect(),
        ))
    }
}

fn raw_ambient_visibility(
    backend: &dyn RtBackend,
    settings: &RenderSettings,
    input: PrimaryInput<'_>,
    history_frame: u32,
    control: &Control,
) -> Result<Vec<f32>, RenderError> {
    let radius = settings.hybrid.ao_radius;
    let mut visibility = vec![1.0; input.positions.len()];
    let width = settings.width as usize;
    let height = settings.height as usize;
    let quad_width = width.div_ceil(2);
    let quads = quad_width * height.div_ceil(2);
    let quads_per_batch = PIXELS_PER_BATCH / 4;
    let phase = history_frame as usize % 4;
    let limit = radius * 0.15;
    let epsilon = input.epsilon.min(radius * 0.01);
    let mut rays = Vec::with_capacity(PIXELS_PER_BATCH);
    let mut receivers = Vec::with_capacity(PIXELS_PER_BATCH);
    for first in (0..quads).step_by(quads_per_batch) {
        if control.is_cancelled() {
            return Err(RenderError::Cancelled);
        }
        rays.clear();
        receivers.clear();
        for quad in first..(first + quads_per_batch).min(quads) {
            let x = 2 * (quad % quad_width);
            let y = 2 * (quad / quad_width);
            let mut representatives = [None; 4];
            for (order, lane) in (phase..phase + 4).map(|lane| lane % 4).enumerate() {
                let px = x + lane % 2;
                let py = y + lane / 2;
                if px >= width || py >= height {
                    continue;
                }
                let i = py * width + px;
                let material = input.positions[i][3];
                let n = xyz(input.normals[i]).normalize_or_zero();
                if material < 0.5 || n == DVec3::ZERO {
                    continue;
                }
                let p = xyz(input.positions[i]);
                let existing = representatives.iter().flatten().find_map(
                    |&(other_p, other_n, other_material, ray)| {
                        let delta: DVec3 = p - other_p;
                        (material == other_material
                            && n.dot(other_n) >= 0.95
                            && delta.length_squared() <= limit * limit
                            && delta.dot(n).abs() <= limit * 0.1
                            && delta.dot(other_n).abs() <= limit * 0.1)
                            .then_some(ray)
                    },
                );
                let ray = existing.unwrap_or_else(|| {
                    let ray = rays.len();
                    representatives[order] = Some((p, n, material, ray));
                    let mut rng = Rng::new(settings.seed ^ u64::from(history_frame), i as u64);
                    rays.push(Ray {
                        origin: p + n * epsilon,
                        direction: to_world(n, cosine_hemisphere(rng.f2())),
                        t_max: radius,
                    });
                    ray
                });
                receivers.push((i, ray));
            }
        }
        let blocked = backend.occluded(&rays)?;
        for &(i, ray) in &receivers {
            visibility[i] = if blocked[ray] { 0.0 } else { 1.0 };
        }
    }

    Ok(visibility)
}

impl HybridView {
    pub fn direct_shadows<'a>(
        &mut self,
        snapshot: &Snapshot,
        settings: &RenderSettings,
        input: impl Into<PrimarySource<'a>>,
        control: &Control,
        gpu: Option<MaterialGpu<'_>>,
    ) -> Result<ShadowSignal, RenderError> {
        let lights: Vec<_> = lights::prepare(snapshot, settings.default_light)?
            .into_iter()
            .filter(lights::PLight::casts_shadow)
            .collect();
        if lights.is_empty() {
            return Ok(ShadowSignal::Cpu(Vec::new()));
        }
        if control.is_cancelled() {
            return Err(RenderError::Cancelled);
        }
        let input = input.into();
        if self.geometry.is_none() {
            self.geometry = Some(PrimaryGeometry::new(snapshot)?);
        }
        let geometry = self.geometry.as_ref().expect("prepared shading geometry");
        let (kind, backend) = self.backend.as_ref().expect("prepared ray backend");
        let history = self
            .shadows
            .entry(input.jitter.map(f32::to_bits))
            .or_default();
        let width = settings.width as usize;
        let limit = geometry.filter_limit(snapshot, width);
        let inline = match (gpu, backend.inline_scene()) {
            (Some(gpu), Some(scene)) => (|| {
                let MaterialGpu {
                    primary:
                        AmbientGpu {
                            device,
                            queue,
                            textures,
                        },
                    bitmaps,
                    ..
                } = gpu;
                let storage_bindings = if *kind == BackendKind::Compute { 7 } else { 3 };
                if device.limits().max_storage_buffers_per_shader_stage < storage_bindings {
                    return Err(RenderError::Unsupported(
                        "raw direct-shadow bindings exceed device limits".into(),
                    ));
                }
                let attributes =
                    resident_attributes(&mut self.attributes, device, snapshot, &geometry.scene)?;
                let spatial = self
                    .bounce_spatial
                    .get_or_insert_with(|| BounceSpatialProgram::new(device));
                let program =
                    MaterialProgram::get(&mut self.shadow_program, *kind, gpu, |materials| {
                        let source = crate::shader::direct_shadow_source(*kind, materials);
                        DirectShadowProgram::new(device, *kind, source, bitmaps.len())
                    });
                let bindings = DirectShadowBindings {
                    scene,
                    primary: textures,
                    attributes,
                    bitmaps,
                    lights: &lights,
                };
                let frame = DirectShadowFrame::new(
                    snapshot,
                    settings,
                    (input.jitter, input.epsilon),
                    geometry.scene.scale,
                    history.frames(),
                    lights.len(),
                );
                let mut encoder = device.create_command_encoder(&Default::default());
                let filtered = program.encode(
                    device,
                    &mut encoder,
                    bindings,
                    settings,
                    frame,
                    Some(spatial.shadow_pass(limit)),
                )?;
                if let SignalHistory::Gpu { .. } | SignalHistory::Cpu(History { frames: 0, .. }) =
                    history
                {
                    let program = self
                        .bounce_history
                        .get_or_insert_with(|| DiffuseHistoryProgram::new(device));
                    let previous = match history {
                        SignalHistory::Gpu { mean, .. } => Some(&*mean),
                        SignalHistory::Cpu(_) => None,
                    };
                    match program.encode_planes(
                        device,
                        &mut encoder,
                        [settings.width, settings.height],
                        &filtered,
                        previous,
                        2,
                    ) {
                        Ok(mean) => {
                            if control.is_cancelled() {
                                return Err(RenderError::Cancelled);
                            }
                            queue.submit([encoder.finish()]);
                            *history = SignalHistory::Gpu {
                                mean: mean.clone(),
                                device: device.clone(),
                                queue: queue.clone(),
                            };
                            return Ok(ShadowSignal::Gpu(mean));
                        }
                        Err(RenderError::Unsupported(_)) => {}
                        Err(e) => return Err(e),
                    }
                }
                read_encoded((device, queue), encoder, &filtered).map(ShadowSignal::Cpu)
            })(),
            _ => Err(RenderError::Unsupported(
                "no inline direct-shadow scene".into(),
            )),
        };
        let signal = match inline {
            Err(RenderError::Unsupported(_)) => {
                let input = input.read()?;
                let pixels = raw_direct_shadows(
                    (geometry, &**backend),
                    snapshot,
                    settings,
                    input,
                    &lights,
                    history.frames(),
                    control,
                )?;
                if control.is_cancelled() {
                    return Err(RenderError::Cancelled);
                }
                ShadowSignal::Cpu(spatial_filter(width, &input, &pixels, limit))
            }
            result => result?,
        };
        let ShadowSignal::Cpu(filtered) = signal else {
            return Ok(signal);
        };
        if control.is_cancelled() {
            return Err(RenderError::Cancelled);
        }
        if let SignalHistory::Gpu {
            mean,
            device,
            queue,
        } = history
        {
            let cpu = History {
                frames: mean.frames(),
                mean: mean.read_shadow_mean(device, queue)?,
            };
            if control.is_cancelled() {
                return Err(RenderError::Cancelled);
            }
            *history = SignalHistory::Cpu(cpu);
        }
        let SignalHistory::Cpu(history) = history else {
            unreachable!("CPU shadow history after fallback");
        };
        history.accumulate(filtered);
        Ok(ShadowSignal::Cpu(history.mean.clone()))
    }

    #[cfg(test)]
    pub fn shadow_residency(&self) -> Option<(wgpu::Buffer, wgpu::ComputePipeline)> {
        Some((
            self.attributes.as_ref()?.clone(),
            self.shadow_program.as_ref()?.program.pipeline(),
        ))
    }

    #[cfg(test)]
    pub fn reflection_residency(&self) -> Option<(wgpu::Buffer, wgpu::ComputePipeline)> {
        Some((
            self.attributes.as_ref()?.clone(),
            self.reflection_program.as_ref()?.program.pipeline(),
        ))
    }

    #[cfg(test)]
    pub fn diffuse_residency(&self) -> Option<(wgpu::Buffer, wgpu::ComputePipeline)> {
        Some((
            self.attributes.as_ref()?.clone(),
            self.diffuse_program.as_ref()?.program.pipeline(),
        ))
    }
}

fn raw_direct_shadows(
    (geometry, backend): (&PrimaryGeometry, &dyn RtBackend),
    snapshot: &Snapshot,
    settings: &RenderSettings,
    input: PrimaryInput<'_>,
    lights: &[lights::PLight],
    history_frame: u32,
    control: &Control,
) -> Result<Vec<[f32; 8]>, RenderError> {
    let mut pixels = vec![[0.0; 8]; input.positions.len()];
    let mut rays = Vec::with_capacity(PIXELS_PER_BATCH * SHADOW_RAYS);
    let mut samples = Vec::with_capacity(rays.capacity());
    for first in (0..pixels.len()).step_by(PIXELS_PER_BATCH) {
        let end = (first + PIXELS_PER_BATCH).min(pixels.len());
        let primary: Vec<_> = (first..end)
            .filter(|&i| input.positions[i][3] >= 0.5)
            .map(|i| (i, geometry.surface(snapshot, settings, &input, i)))
            .collect();
        for (l, light) in lights.iter().enumerate() {
            if control.is_cancelled() {
                return Err(RenderError::Cancelled);
            }
            rays.clear();
            samples.clear();
            let density = light.light.shadow_density;
            let occluded =
                DVec3::splat(1.0 - density) + DVec3::from(light.light.shadow_color) * density;
            for (i, p) in &primary {
                let stream = (*i as u64).wrapping_mul(lights.len() as u64) + l as u64;
                let mut rng = Rng::new(settings.seed ^ u64::from(history_frame), stream);
                for _ in 0..SHADOW_RAYS {
                    let Some(s) = light.sample(p.position, &mut rng) else {
                        continue;
                    };
                    let cos = p.normal.dot(s.wi);
                    if cos <= 0.0 || p.geometric_normal.dot(s.wi) <= 0.0 {
                        continue;
                    }
                    let (mut fd, mut fs) = p.surface.eval(p.normal, p.view, s.wi);
                    if !light.light.diffuse {
                        fd = DVec3::ZERO;
                    }
                    if !light.light.specular {
                        fs = DVec3::ZERO;
                    }
                    if fd == DVec3::ZERO && fs == DVec3::ZERO {
                        continue;
                    }
                    let mis = if s.pdf > 0.0 {
                        power_heuristic(s.pdf, p.surface.pdf(p.normal, p.view, s.wi))
                    } else {
                        1.0
                    };
                    let weight = s.weight * (cos * mis / SHADOW_RAYS as f64);
                    samples.push((*i, fd * weight, fs * weight));
                    rays.push(Ray {
                        origin: p.position + p.geometric_normal * input.epsilon,
                        direction: s.wi,
                        t_max: (s.dist * (1.0 - 1e-6) - input.epsilon).max(0.0),
                    });
                }
            }
            for ((i, d, s), blocked) in samples.iter().zip(backend.occluded(&rays)?) {
                let factor = if blocked { occluded } else { DVec3::ONE };
                let [dr, dg, db] = (*d * factor).to_array();
                let [sr, sg, sb] = (*s * factor).to_array();
                let total = *d + *s;
                pixels[*i].add_scaled(
                    [dr, dg, db, lum(total), sr, sg, sb, lum(total * factor)].map(|v| v as f32),
                    1.0,
                );
            }
        }
    }
    Ok(pixels)
}

impl HybridView {
    pub fn reflections<'a>(
        &mut self,
        snapshot: &Snapshot,
        settings: &RenderSettings,
        input: impl Into<PrimarySource<'a>>,
        control: &Control,
        gpu: Option<MaterialGpu<'_>>,
    ) -> Result<BounceSignal, RenderError> {
        self.indirect(
            Bounce::Reflection,
            snapshot,
            settings,
            input.into(),
            control,
            gpu,
        )
    }

    pub fn diffuse<'a>(
        &mut self,
        snapshot: &Snapshot,
        settings: &RenderSettings,
        input: impl Into<PrimarySource<'a>>,
        control: &Control,
        gpu: Option<MaterialGpu<'_>>,
    ) -> Result<BounceSignal, RenderError> {
        self.indirect(
            Bounce::Diffuse,
            snapshot,
            settings,
            input.into(),
            control,
            gpu,
        )
    }

    fn indirect(
        &mut self,
        bounce: Bounce,
        snapshot: &Snapshot,
        settings: &RenderSettings,
        input: PrimarySource<'_>,
        control: &Control,
        gpu: Option<MaterialGpu<'_>>,
    ) -> Result<BounceSignal, RenderError> {
        if control.is_cancelled() {
            return Err(RenderError::Cancelled);
        }
        if self.geometry.is_none() {
            self.geometry = Some(PrimaryGeometry::new(snapshot)?);
        }
        let geometry = self.geometry.as_ref().expect("prepared shading geometry");
        let (kind, backend) = self.backend.as_ref().expect("prepared ray backend");
        let lights = lights::prepare(snapshot, settings.default_light)?;
        let history = match bounce {
            Bounce::Reflection => &mut self.reflections,
            Bounce::Diffuse => &mut self.gi,
        }
        .entry(input.jitter.map(f32::to_bits))
        .or_default();
        let width = settings.width as usize;
        let limit = geometry.filter_limit(snapshot, width);
        let frame = ReflectionInput {
            snapshot,
            settings,
            jitter: input.jitter,
            epsilon: input.epsilon,
            scale: geometry.scene.scale,
            history: history.frames(),
        };
        let inline = match (gpu, backend.inline_scene()) {
            (Some(gpu), Some(scene)) => (|| {
                let AmbientGpu {
                    device,
                    queue,
                    textures,
                } = gpu.primary;
                let storage_bindings = if *kind == BackendKind::Compute { 7 } else { 3 };
                let limits = device.limits();
                let frame_textures = 2 + usize::from(matches!(bounce, Bounce::Reflection));
                if limits.max_storage_buffers_per_shader_stage < storage_bindings
                    || gpu.bitmaps.len() + frame_textures
                        > limits.max_sampled_textures_per_shader_stage as usize
                {
                    return Err(RenderError::Unsupported(
                        "raw bounce bindings exceed device limits".into(),
                    ));
                }
                let attributes =
                    resident_attributes(&mut self.attributes, device, snapshot, &geometry.scene)?;
                let cache = match bounce {
                    Bounce::Reflection => &mut self.reflection_program,
                    Bounce::Diffuse => &mut self.diffuse_program,
                };
                let entry = BounceEntry::live(bounce);
                let program = MaterialProgram::get(cache, *kind, gpu, |materials| {
                    ReflectionProgram::for_entry(
                        device,
                        *kind,
                        entry.source(*kind, materials),
                        gpu.bitmaps.len(),
                        entry,
                    )
                });
                let bindings = || ReflectionBindings {
                    scene,
                    primary: textures,
                    attributes,
                    bitmaps: gpu.bitmaps,
                    lights: &lights,
                };
                if !matches!(entry, BounceEntry::Diffuse { reduced: true }) {
                    let spatial = self
                        .bounce_spatial
                        .get_or_insert_with(|| BounceSpatialProgram::new(device));
                    if frame.history == 0 || matches!(history, BounceHistory::Gpu { .. }) {
                        let mut encoder = device.create_command_encoder(&Default::default());
                        let filtered = program.encode(
                            (device, queue),
                            &mut encoder,
                            bindings(),
                            frame,
                            Some(spatial.pass(limit)),
                        )?;
                        let program = self
                            .bounce_history
                            .get_or_insert_with(|| DiffuseHistoryProgram::new(device));
                        let previous = match history {
                            BounceHistory::Gpu { mean, .. } => Some(&*mean),
                            BounceHistory::Cpu(_) => None,
                        };
                        match program.encode(
                            device,
                            &mut encoder,
                            [settings.width, settings.height],
                            &filtered,
                            previous,
                        ) {
                            Ok(mean) => {
                                if control.is_cancelled() {
                                    return Err(RenderError::Cancelled);
                                }
                                queue.submit([encoder.finish()]);
                                *history = BounceHistory::Gpu {
                                    mean: mean.clone(),
                                    device: device.clone(),
                                    queue: queue.clone(),
                                };
                                return Ok((BounceSignal::Gpu(mean), true));
                            }
                            Err(RenderError::Unsupported(_)) => {}
                            Err(e) => return Err(e),
                        }
                    }
                    program
                        .read_spatial((device, queue), bindings(), frame, spatial.pass(limit))
                        .map(|pixels| (BounceSignal::Cpu(pixels), true))
                } else {
                    program
                        .read((device, queue), bindings(), frame)
                        .map(|pixels| (BounceSignal::Cpu(pixels), false))
                }
            })(),
            _ => Err(RenderError::Unsupported("no inline bounce scene".into())),
        };
        let (signal, spatial_done) = match inline {
            Err(RenderError::Unsupported(_)) => (
                BounceSignal::Cpu(raw_indirect(
                    (geometry, &**backend),
                    bounce,
                    frame,
                    input.read()?,
                    &lights,
                    control,
                )?),
                false,
            ),
            result => result?,
        };
        let BounceSignal::Cpu(pixels) = signal else {
            return Ok(signal);
        };
        if control.is_cancelled() {
            return Err(RenderError::Cancelled);
        }
        let filtered = if spatial_done {
            pixels
        } else {
            spatial_filter(width, &input.read()?, &pixels, limit)
        };
        if control.is_cancelled() {
            return Err(RenderError::Cancelled);
        }
        // Move the accepted mean to the CPU only when adopting a fallback
        // frame, even if inline GPU inputs are unavailable to this call.
        if let BounceHistory::Gpu {
            mean,
            device,
            queue,
        } = history
        {
            let cpu = History {
                frames: mean.frames(),
                mean: mean.read_mean(device, queue)?,
            };
            if control.is_cancelled() {
                return Err(RenderError::Cancelled);
            }
            *history = BounceHistory::Cpu(cpu);
        }
        let BounceHistory::Cpu(history) = history else {
            unreachable!("CPU history after fallback");
        };
        history.accumulate(filtered);
        Ok(BounceSignal::Cpu(history.mean.clone()))
    }
}

fn raw_indirect(
    (geometry, backend): (&PrimaryGeometry, &dyn RtBackend),
    bounce: Bounce,
    ReflectionInput {
        snapshot,
        settings,
        history,
        ..
    }: ReflectionInput<'_>,
    input: PrimaryInput<'_>,
    lights: &[lights::PLight],
    control: &Control,
) -> Result<Vec<[f32; 4]>, RenderError> {
    let mut pixels = vec![[0.0; 4]; input.positions.len()];
    let mut rays = Vec::with_capacity(PIXELS_PER_BATCH * BOUNCE_RAYS);
    let mut samples = Vec::with_capacity(rays.capacity());
    let mut secondary = Vec::with_capacity(rays.capacity());
    let seed = settings.seed ^ u64::from(history);
    for first in (0..pixels.len()).step_by(PIXELS_PER_BATCH) {
        if control.is_cancelled() {
            return Err(RenderError::Cancelled);
        }
        let end = (first + PIXELS_PER_BATCH).min(pixels.len());
        rays.clear();
        samples.clear();
        secondary.clear();
        for i in (first..end).filter(|&i| input.positions[i][3] >= 0.5) {
            let p = geometry.surface(snapshot, settings, &input, i);
            let mut rng = Rng::new(seed, i as u64);
            for sample in 0..BOUNCE_RAYS {
                let Some((wi, weight)) = bounce.sample(&p, sample, &mut rng) else {
                    continue;
                };
                if p.geometric_normal.dot(wi) <= 0.0 {
                    continue;
                }
                rays.push(Ray {
                    origin: p.position + p.geometric_normal * input.epsilon,
                    direction: wi,
                    t_max: f64::INFINITY,
                });
                samples.push((i, sample, weight / BOUNCE_RAYS as f64));
            }
        }
        for ((ray, &(i, sample, weight)), hit) in
            rays.iter().zip(&samples).zip(backend.trace(&rays)?)
        {
            let radiance = if let Some(h) = hit {
                let geom = geometry.scene.geometry(
                    snapshot,
                    ray.origin,
                    ray.direction,
                    &Hit {
                        t: h.t,
                        inst: h.instance,
                        tri: h.triangle,
                        u: h.u,
                        v: h.v,
                    },
                );
                let p = geometry.shade(snapshot, geom, h.instance, -ray.direction);
                let emission = p.surface.emission;
                if !lights.is_empty() {
                    secondary.push(Secondary {
                        pixel: i,
                        stream: (i * BOUNCE_RAYS + sample) as u64,
                        weight,
                        point: p,
                    });
                }
                emission
            } else {
                bounce.miss(snapshot, ray.direction)
            };
            add_rgb(&mut pixels[i], radiance * weight);
        }
        for (index, light) in lights.iter().enumerate() {
            if control.is_cancelled() {
                return Err(RenderError::Cancelled);
            }
            add_secondary_direct(
                backend,
                light,
                &secondary,
                &mut pixels,
                seed ^ 0xed20e2d079fa645b ^ index as u64,
                input.epsilon,
            )?;
        }
    }
    Ok(pixels)
}

struct Secondary {
    pixel: usize,
    stream: u64,
    weight: DVec3,
    point: PrimarySurface,
}

fn add_rgb(pixel: &mut [f32; 4], value: DVec3) {
    pixel.add_scaled(value.extend(0.0).to_array().map(|v| v as f32), 1.0);
}

fn secondary_visibility_ray(
    position: DVec3,
    geometric_normal: DVec3,
    direction: DVec3,
    distance: f64,
    epsilon: f64,
) -> Ray {
    // The batched reference also sends f32 rays to the selected backend.
    let offset = epsilon.max(64. * f64::from(f32::EPSILON) * position.abs().max_element());
    let side = if geometric_normal.dot(direction) < 0. {
        -1.
    } else {
        1.
    };
    Ray {
        origin: position + geometric_normal * (side * offset),
        direction,
        t_max: (distance * (1. - 1e-6) - offset).max(0.),
    }
}

fn add_secondary_direct(
    backend: &dyn RtBackend,
    light: &lights::PLight,
    secondary: &[Secondary],
    pixels: &mut [[f32; 4]],
    seed: u64,
    epsilon: f64,
) -> Result<(), RenderError> {
    let mut rays = Vec::new();
    let mut contributions = Vec::new();
    for s in secondary {
        let p = &s.point;
        let Some(sample) = light.sample(p.position, &mut Rng::new(seed, s.stream)) else {
            continue;
        };
        let cos = p.normal.dot(sample.wi);
        if cos <= 0.0 || p.geometric_normal.dot(sample.wi) <= 0.0 {
            continue;
        }
        let (d, r) = p.surface.eval(p.normal, p.view, sample.wi);
        let value = ((if light.light.diffuse { d } else { DVec3::ZERO })
            + if light.light.specular { r } else { DVec3::ZERO })
            * (cos * sample.weight)
            * s.weight;
        if value == DVec3::ZERO {
            continue;
        }
        if light.casts_shadow() {
            rays.push(secondary_visibility_ray(
                p.position,
                p.geometric_normal,
                sample.wi,
                sample.dist,
                epsilon,
            ));
            contributions.push((s.pixel, value));
        } else {
            add_rgb(&mut pixels[s.pixel], value);
        }
    }
    if !rays.is_empty() {
        let density = light.light.shadow_density;
        let tint = DVec3::splat(1.0 - density) + DVec3::from(light.light.shadow_color) * density;
        for ((pixel, value), blocked) in contributions.into_iter().zip(backend.occluded(&rays)?) {
            add_rgb(
                &mut pixels[pixel],
                if blocked { value * tint } else { value },
            );
        }
    }
    Ok(())
}

struct PrimaryGeometry {
    scene: Scene,
    /// Cumulative end indices in the raster triangle stream, in instance order.
    ends: Vec<usize>,
}

#[path = "ambient.rs"]
mod ambient;

#[path = "ambient_history.rs"]
mod ambient_history;

#[path = "direct_shadow.rs"]
mod direct_shadow;

#[path = "bounce_spatial.rs"]
mod bounce_spatial;

#[path = "diffuse_history.rs"]
mod diffuse_history;

#[cfg(test)]
#[path = "receiver_tests.rs"]
mod receiver_tests;

#[cfg(test)]
#[path = "direct_shadow_tests.rs"]
mod direct_shadow_tests;

#[path = "reflection.rs"]
mod reflection;

#[cfg(test)]
#[path = "reflection_tests.rs"]
mod reflection_tests;

struct PrimarySurface {
    position: DVec3,
    normal: DVec3,
    geometric_normal: DVec3,
    view: DVec3,
    surface: Surface,
}

impl PrimaryGeometry {
    fn new(snapshot: &Snapshot) -> Result<Self, RenderError> {
        let scene = Scene::build(snapshot)?;
        let mut end = 0;
        let ends = snapshot
            .instances
            .iter()
            .map(|i| {
                end += snapshot.meshes[i.mesh].triangles.len();
                end
            })
            .collect();
        Ok(Self { scene, ends })
    }

    fn surface(
        &self,
        snap: &Snapshot,
        settings: &RenderSettings,
        g: &PrimaryInput<'_>,
        i: usize,
    ) -> PrimarySurface {
        let position = xyz(g.positions[i]);
        let packed = g.normals[i][3] as usize - 1;
        let inst = self.ends.partition_point(|&end| end <= packed);
        let tri = packed - inst.checked_sub(1).map_or(0, |j| self.ends[j]);
        let geom = self.scene.geometry_at(snap, position, inst, tri);
        let w = settings.width as usize;
        let (_, d) = snap.camera.ray(
            (i % w) as f64 + 0.5 - f64::from(g.jitter[0]),
            (i / w) as f64 + 0.5 - f64::from(g.jitter[1]),
            settings.width,
            settings.height,
        );
        self.shade(snap, geom, inst, -d)
    }

    fn filter_limit(&self, snapshot: &Snapshot, width: usize) -> f64 {
        3.0 * match snapshot.camera.projection {
            forge_render_api::Projection::Orthographic { width: w } => w / width as f64,
            _ => self.scene.scale / width as f64,
        }
    }

    fn shade(&self, snap: &Snapshot, geom: HitGeom, inst: usize, view: DVec3) -> PrimarySurface {
        let mat = &snap.materials[self.scene.insts[inst].material];
        let surface = Surface::at(&mat.graph, &*mat.sampler, &geom, view, self.scene.scale);
        let sign = if geom.ng.dot(view) > 0.0 { 1.0 } else { -1.0 };
        let geometric_normal = geom.ng * sign;
        let n = surface.n * sign;
        let normal = if n.dot(geometric_normal) < 0.0 {
            geometric_normal
        } else {
            n
        };
        PrimarySurface {
            position: geom.p,
            normal,
            geometric_normal,
            view,
            surface,
        }
    }
}

fn xyz([x, y, z, _]: [f32; 4]) -> DVec3 {
    DVec3::new(f64::from(x), f64::from(y), f64::from(z))
}

trait Signal: Copy {
    fn add_scaled(&mut self, value: Self, weight: f32);
    fn mean_update(&mut self, value: Self, weight: f32);
    fn scale(self, factor: f32) -> Self;
}

impl Signal for f32 {
    fn add_scaled(&mut self, value: Self, weight: f32) {
        *self += value * weight;
    }
    fn mean_update(&mut self, value: Self, weight: f32) {
        *self += (value - *self) * weight;
    }
    fn scale(self, factor: f32) -> Self {
        self * factor
    }
}

impl<const N: usize> Signal for [f32; N] {
    fn add_scaled(&mut self, value: Self, weight: f32) {
        for (a, b) in self.iter_mut().zip(value) {
            a.add_scaled(b, weight);
        }
    }
    fn mean_update(&mut self, value: Self, weight: f32) {
        for (a, b) in self.iter_mut().zip(value) {
            a.mean_update(b, weight);
        }
    }
    fn scale(self, factor: f32) -> Self {
        self.map(|v| v * factor)
    }
}

impl<T: Signal> History<T> {
    fn accumulate(&mut self, filtered: Vec<T>) {
        self.frames = self.frames.saturating_add(1);
        if self.mean.is_empty() {
            self.mean = filtered;
        } else {
            let weight = 1.0 / self.frames as f32;
            for (mean, new) in self.mean.iter_mut().zip(filtered) {
                mean.mean_update(new, weight);
            }
        }
    }
}

fn spatial_filter<T: Signal>(width: usize, g: &PrimaryInput<'_>, mask: &[T], limit: f64) -> Vec<T> {
    let height = mask.len() / width;
    mask.iter()
        .enumerate()
        .map(|(i, &value)| {
            if g.positions[i][3] < 0.5 {
                return value;
            }
            let x = i % width;
            let y = i / width;
            let p = xyz(g.positions[i]);
            let n = xyz(g.normals[i]);
            let mut sum = value.scale(2.0);
            let mut weight = 2.0_f32;
            for ny in y.saturating_sub(1)..=(y + 1).min(height - 1) {
                for nx in x.saturating_sub(1)..=(x + 1).min(width - 1) {
                    let j = ny * width + nx;
                    if j == i || g.positions[j][3] != g.positions[i][3] {
                        continue;
                    }
                    let delta = xyz(g.positions[j]) - p;
                    if n.dot(xyz(g.normals[j])) < 0.95
                        || delta.length_squared() > limit * limit
                        || delta.dot(n).abs() > limit * 0.1
                    {
                        continue;
                    }
                    sum.add_scaled(mask[j], 1.0);
                    weight += 1.0;
                }
            }
            sum.scale(weight.recip())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ray::{RayHit, SceneStats};
    use std::sync::{Mutex, OnceLock};

    fn gpu(hardware: bool) -> Option<(wgpu::Device, wgpu::Queue)> {
        type DeviceRequest = OnceLock<Result<(wgpu::Device, wgpu::Queue), String>>;
        static COMPUTE: DeviceRequest = OnceLock::new();
        static HARDWARE: DeviceRequest = OnceLock::new();
        let result = if hardware {
            HARDWARE.get_or_init(crate::request_rt_device)
        } else {
            COMPUTE.get_or_init(crate::request_default_device)
        };
        match result {
            Ok(gpu) => Some(gpu.clone()),
            Err(err) if std::env::var("FORGE_REQUIRE_GPU").as_deref() == Ok("1") => {
                panic!("FORGE_REQUIRE_GPU=1 but no GPU: {err}");
            }
            Err(err) => {
                eprintln!("skipping GPU test: {err}");
                None
            }
        }
    }

    #[test]
    fn gpu_history_matches_cpu_without_overwriting_previous_mean() {
        let _serial = crate::gpu_test_serial();
        let Some((device, queue)) = gpu(false) else {
            return;
        };
        for planes in [1, 2] {
            check_gpu_history(&device, &queue, planes);
        }
    }

    fn check_gpu_history(device: &wgpu::Device, queue: &wgpu::Queue, planes: usize) {
        use forge_render_gpu::{await_mapped, map_read};
        use wgpu::{BufferUsages as Usage, util::DeviceExt};

        const W: usize = 19;
        const H: usize = 11;
        const STRIDE: usize = W.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize / 16);
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: None,
            source: wgpu::ShaderSource::Wgsl(crate::shader::DIFFUSE_HISTORY_WGSL.into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: None,
            layout: None,
            module: &module,
            entry_point: Some("diffuse_history"),
            compilation_options: Default::default(),
            cache: None,
        });
        let layout = pipeline.get_bind_group_layout(0);
        let init = |contents: &[u8], usage| {
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: None,
                contents,
                usage,
            })
        };
        let padded_pixels = planes * STRIDE * H;
        let dirty = vec![[123.0_f32; 4]; padded_pixels];
        let dirty = bytemuck::cast_slice(&dirty);
        let initial = init(dirty, Usage::STORAGE);
        let frames: Vec<Vec<[f32; 4]>> = [0.0, 512.0, -3.0, 9.0, 2.0]
            .into_iter()
            .map(|shift| {
                (0..planes * W * H)
                    .map(|i| {
                        if shift == 0.0 && (i / planes) % W == W - 1 {
                            [0.0; 4]
                        } else {
                            let v = (i as f32 - 93.0) * 0.125;
                            [v + shift, -2.0 * v - shift, shift - v, v * 0.25 + shift]
                        }
                    })
                    .collect()
            })
            .collect();
        let size = dirty.len() as u64;
        // Order: first, abandoned, second, third, saturated. Third reads second;
        // both second and saturated read first, even after the abandoned dispatch.
        let steps = [
            (None, 0_u32),
            (Some(0), 1),
            (Some(0), 1),
            (Some(2), 2),
            (Some(0), u32::MAX),
        ];
        let staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: size * steps.len() as u64,
            usage: Usage::COPY_DST | Usage::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        let mut outputs = Vec::new();
        let mut references: Vec<History<[f32; 4]>> = Vec::new();
        for (i, (parent, count)) in steps.into_iter().enumerate() {
            let weight = 1.0 / count.saturating_add(1) as f32;
            let params = [
                W as u32,
                H as u32,
                STRIDE as u32,
                count,
                weight.to_bits(),
                planes as u32,
                0,
                0,
            ];
            let uniform = init(bytemuck::bytes_of(&params), Usage::UNIFORM);
            let input = init(bytemuck::cast_slice(&frames[i]), Usage::STORAGE);
            let output = init(dirty, Usage::STORAGE | Usage::COPY_SRC);
            let buffers = [
                &uniform,
                &input,
                parent.map_or(&initial, |p| &outputs[p]),
                &output,
            ];
            let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &layout,
                entries: &std::array::from_fn::<_, 4, _>(|slot| wgpu::BindGroupEntry {
                    binding: slot as u32,
                    resource: buffers[slot].as_entire_binding(),
                }),
            });
            {
                let mut pass = encoder.begin_compute_pass(&Default::default());
                pass.set_pipeline(&pipeline);
                pass.set_bind_group(0, &group, &[]);
                pass.dispatch_workgroups(
                    (STRIDE as u32).div_ceil(8),
                    (H as u32).div_ceil(8),
                    planes as u32,
                );
            }
            let mut history = History {
                frames: count,
                mean: parent.map_or_else(Vec::new, |p| references[p].mean.clone()),
            };
            history.accumulate(frames[i].clone());
            assert_eq!(history.frames, count.saturating_add(1));
            references.push(history);
            outputs.push(output);
        }
        for (i, output) in outputs.iter().enumerate() {
            encoder.copy_buffer_to_buffer(output, 0, &staging, i as u64 * size, size);
        }
        queue.submit([encoder.finish()]);
        let slice = staging.slice(..);
        await_mapped(device, &map_read(&slice)).unwrap();
        let mapped = slice.get_mapped_range().unwrap();
        let actual: &[[f32; 4]] = bytemuck::cast_slice(&mapped);
        assert_eq!(actual.len(), references.len() * padded_pixels);
        for (i, (rows, cpu)) in actual
            .chunks_exact(padded_pixels)
            .zip(&references)
            .enumerate()
        {
            for (row_index, row) in rows.as_chunks::<STRIDE>().0.iter().enumerate() {
                let (plane, y) = (row_index / H, row_index % H);
                for (x, pixel) in row.iter().enumerate() {
                    if x >= W {
                        assert_eq!(pixel.map(f32::to_bits), [0; 4], "padding at {x},{y}");
                        continue;
                    }
                    let expected = cpu.mean[planes * (y * W + x) + plane];
                    if i == 0 {
                        assert_eq!(pixel.map(f32::to_bits), expected.map(f32::to_bits));
                    } else {
                        for (&sample, expected) in pixel.iter().zip(expected) {
                            let scale = if i == 4 && x == W - 1 {
                                assert_ne!(expected, 0.0);
                                expected.abs()
                            } else {
                                expected.abs().max(1.0)
                            };
                            assert!(
                                (sample - expected).abs() <= 2e-6 * scale,
                                "history {i} at {x},{y}: {sample} != {expected}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn gpu_shadow_history_copies_both_planes_and_restores_interleaved_cpu_order() {
        let _serial = crate::gpu_test_serial();
        use forge_render_gpu::{await_mapped, map_read};
        use wgpu::{BufferUsages as Usage, util::DeviceExt};

        let Some((device, queue)) = gpu(false) else {
            return;
        };
        const W: usize = 19;
        const H: usize = 11;
        const STRIDE: usize = W.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize / 16);
        const PLANE: usize = STRIDE * H;
        let film = [W as u32, H as u32];
        let extent = wgpu::Extent3d {
            width: film[0],
            height: film[1],
            depth_or_array_layers: 4,
        };
        let layers = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba32Float,
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let sentinels = [[91.0_f32, -7., 23., 3.], [17., 22., -3., 12.]];
        for (layer, value) in [0, 3].into_iter().zip(sentinels) {
            let mut dst = layers.as_image_copy();
            dst.origin.z = layer;
            queue.write_texture(
                dst,
                bytemuck::cast_slice(&[value; W * H]),
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(film[0] * 16),
                    rows_per_image: None,
                },
                wgpu::Extent3d {
                    depth_or_array_layers: 1,
                    ..extent
                },
            );
        }
        let program = DiffuseHistoryProgram::new(&device);
        let mut encoder = device.create_command_encoder(&Default::default());
        let mut reference = History::default();
        let mut accepted = None;
        for shift in [0., 128., 2.] {
            let samples: Vec<[f32; 4]> = (0..W * H)
                .flat_map(|i| {
                    let x = i as f32 * 0.125;
                    if i % W == W - 1 {
                        [[0.; 4]; 2]
                    } else {
                        [
                            [x, x + shift, 3., 2. + shift],
                            [x + 10., 5., x, 1. + x + 2. * shift],
                        ]
                    }
                })
                .collect();
            let signal = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: None,
                contents: bytemuck::cast_slice(&samples),
                usage: Usage::STORAGE,
            });
            if shift == 0. {
                let alignment = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
                let max_pitch = u32::MAX / alignment * alignment;
                for invalid_film in [[0, film[1]], [max_pitch / 16, u32::MAX]] {
                    assert!(matches!(
                        program.encode_planes(
                            &device,
                            &mut encoder,
                            invalid_film,
                            &signal,
                            None,
                            2
                        ),
                        Err(RenderError::Unsupported(_)),
                    ));
                }
            }
            let pending = program
                .encode_planes(&device, &mut encoder, film, &signal, accepted.as_ref(), 2)
                .unwrap();
            if shift != 128. {
                reference.accumulate(samples);
                assert_eq!(pending.frames(), reference.frames);
                accepted = Some(pending);
            }
        }
        let accepted = accepted.unwrap();
        accepted.copy_plane_to_layer(&mut encoder, &layers, 0, 1);
        accepted.copy_plane_to_layer(&mut encoder, &layers, 1, 2);
        let staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: (4 * PLANE * 16) as u64,
            usage: Usage::COPY_DST | Usage::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            layers.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &staging,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some((STRIDE * 16) as u32),
                    rows_per_image: Some(film[1]),
                },
            },
            extent,
        );
        queue.submit([encoder.finish()]);
        let slice = staging.slice(..);
        await_mapped(&device, &map_read(&slice)).unwrap();
        let mapped = slice.get_mapped_range().unwrap();
        let copied: &[[f32; 4]] = bytemuck::cast_slice(&mapped);
        let fallback = accepted.read_mean(&device, &queue).unwrap();
        assert_eq!(fallback, reference.mean);
        for (i, pair) in reference.mean.as_chunks::<2>().0.iter().enumerate() {
            let pixel = i / W * STRIDE + i % W;
            assert_eq!(copied[pixel], sentinels[0]);
            assert_eq!(copied[PLANE + pixel], pair[0]);
            assert_eq!(copied[2 * PLANE + pixel], pair[1]);
            assert_eq!(copied[3 * PLANE + pixel], sentinels[1]);
        }
    }

    #[test]
    fn gpu_ambient_history_preserves_raw_mean_and_copies_both_lighting_formats() {
        use super::ambient_history::{AmbientHistory, AmbientHistoryFrame, AmbientHistoryProgram};
        use forge_render_gpu::{await_mapped, map_read};
        use wgpu::{BufferUsages as Usage, TextureFormat, util::DeviceExt};

        let _serial = crate::gpu_test_serial();
        let Some((device, queue)) = gpu(false) else {
            return;
        };
        const W: u32 = 19;
        const H: u32 = 11;
        let program = AmbientHistoryProgram::new(&device);
        let mut accepted: Option<AmbientHistory> = None;
        let mut cpu = History::default();
        for (step, (format, strength)) in [
            (TextureFormat::R32Float, 1.0),
            (TextureFormat::Rgba32Float, 1.0),
            (TextureFormat::Rgba32Float, 0.35),
            (TextureFormat::R32Float, 0.75),
        ]
        .into_iter()
        .enumerate()
        {
            let samples: Vec<f32> = (0..W * H)
                .map(|i| match i % W {
                    x if x == W - 1 => 1.0,
                    0 if step < 3 => 0.0,
                    1 if step == 0 => f32::EPSILON / 16.0,
                    _ => ((i * 17 + step as u32 * 23) % 97) as f32 / 101.0,
                })
                .collect();
            let filtered = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: None,
                contents: bytemuck::cast_slice(&samples),
                usage: Usage::STORAGE,
            });
            let mut encoder = device.create_command_encoder(&Default::default());
            let frame = AmbientHistoryFrame {
                film: [W, H],
                strength,
                format,
            };
            if step == 0 {
                for film in [[0, H], [u32::MAX, H], [W, u32::MAX]] {
                    assert!(matches!(
                        program.encode(
                            &device,
                            &mut encoder,
                            &filtered,
                            None,
                            AmbientHistoryFrame { film, ..frame },
                        ),
                        Err(RenderError::Unsupported(_))
                    ));
                }
            } else if step == 3 {
                cpu.frames = u32::MAX;
                accepted.as_mut().unwrap().frames = u32::MAX;
            }
            let (next, output) = program
                .encode(&device, &mut encoder, &filtered, accepted.as_ref(), frame)
                .unwrap();
            if step == 1 {
                queue.submit([encoder.finish()]);
                continue;
            }
            cpu.accumulate(samples);
            assert_eq!(next.frames, cpu.frames);
            let channels = if format == TextureFormat::R32Float {
                1
            } else {
                4
            };
            let layer = u32::from(channels == 4);
            let extent = wgpu::Extent3d {
                width: W,
                height: H,
                depth_or_array_layers: 1 + 2 * layer,
            };
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            for (z, sentinel) in [(0, [2.0_f32, 3., 5., 7.]), (2, [11., 13., 17., 19.])]
                .into_iter()
                .filter(|_| layer != 0)
            {
                let mut dst = texture.as_image_copy();
                dst.origin.z = z;
                queue.write_texture(
                    dst,
                    bytemuck::cast_slice(&[sentinel; (W * H) as usize]),
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(W * 16),
                        rows_per_image: None,
                    },
                    wgpu::Extent3d {
                        depth_or_array_layers: 1,
                        ..extent
                    },
                );
            }
            output.copy_to_layer(&mut encoder, &texture, layer);
            let pitch = (W * channels * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
            let plane = u64::from(pitch * H);
            let staging = device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: plane * u64::from(extent.depth_or_array_layers + 1),
                usage: Usage::COPY_DST | Usage::MAP_READ,
                mapped_at_creation: false,
            });
            encoder.copy_texture_to_buffer(
                texture.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &staging,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(pitch),
                        rows_per_image: Some(H),
                    },
                },
                extent,
            );
            encoder.copy_buffer_to_buffer(
                &output.output,
                0,
                &staging,
                plane * u64::from(extent.depth_or_array_layers),
                plane,
            );
            queue.submit([encoder.finish()]);
            let slice = staging.slice(..);
            await_mapped(&device, &map_read(&slice)).unwrap();
            let mapped = slice.get_mapped_range().unwrap();
            let copied: &[f32] = bytemuck::cast_slice(&mapped);
            let mean = next.read_mean(&device, &queue).unwrap();
            assert_eq!(mean.len(), cpu.mean.len());
            let stride = (pitch / 4) as usize;
            let plane = stride * H as usize;
            for (i, (&actual, &expected)) in mean.iter().zip(&cpu.mean).enumerate() {
                if step == 0 || i % W as usize == W as usize - 1 {
                    assert_eq!(actual.to_bits(), expected.to_bits());
                } else if step == 3 && i % W as usize == 0 && expected > 0.0 {
                    assert!((actual - expected).abs() <= 2e-6 * expected);
                } else {
                    assert!((actual - expected).abs() <= 2e-6);
                }
                let offset = i / W as usize * stride + i % W as usize * channels as usize;
                let pixel = offset + layer as usize * plane;
                if expected == 1.0 {
                    assert_eq!(copied[pixel].to_bits(), 1.0_f32.to_bits());
                } else if step == 0 && i % W as usize == 1 {
                    assert_eq!(copied[pixel].to_bits(), 0);
                } else {
                    assert!((copied[pixel] - (1.0 - (1.0 - expected) * strength)).abs() <= 2e-6);
                }
                if layer != 0 {
                    assert_eq!(copied[offset..offset + 4], [2., 3., 5., 7.]);
                    assert!(
                        copied[pixel + 1..pixel + 4]
                            .iter()
                            .all(|x| x.to_bits() == 0)
                    );
                    assert_eq!(
                        copied[2 * plane + offset..2 * plane + offset + 4],
                        [11., 13., 17., 19.]
                    );
                }
            }
            for row in copied[extent.depth_or_array_layers as usize * plane..].chunks_exact(stride)
            {
                assert!(
                    row[(W * channels) as usize..]
                        .iter()
                        .all(|x| x.to_bits() == 0)
                );
            }
            accepted = Some(next);
        }
    }

    #[test]
    fn gpu_raw_and_live_ao_match_cpu_on_cropped_film() {
        let _serial = crate::gpu_test_serial();
        use forge_render_api::{Instance, MaterialData, MeshData};
        use glam::DMat4;

        for hardware in [false, true] {
            let Some((device, queue)) = gpu(hardware) else {
                return;
            };
            let snapshot = Snapshot {
                meshes: vec![MeshData::new(
                    vec![[-10., -10., 0.], [10., -10., 0.], [0., 10., 0.]],
                    vec![[0, 1, 2]],
                )],
                instances: vec![Instance::new(0, DMat4::IDENTITY, 0, 1)],
                materials: vec![MaterialData::new(
                    "occluder",
                    forge_material::ir::ShadingGraph {
                        nodes: vec![],
                        outputs: Default::default(),
                    },
                )],
                ..Snapshot::default()
            };
            let (kind, mut backend) = ray::on_device(device.clone(), queue.clone()).unwrap();
            assert_eq!(kind, ray::enabled_backend(&device));
            backend.update_scene(&snapshot).unwrap();
            let mut settings = RenderSettings {
                width: 3,
                height: 3,
                seed: 0x1234_abcd_f00d_5678,
                ..RenderSettings::default()
            };
            settings.hybrid.ao_radius = 1.0;
            let positions = [
                [0.00, 0., -0.005, 1.],
                [0.01, 0., 0.005, 1.], // Reuse despite different own-ray visibility.
                [0.; 4],               // Clear outside the crop.
                [0.02, 0., -0.08, 1.], // Same material, incompatible depth.
                [0.03, 0., 0.005, 2.], // Incompatible material.
                [0.04, 0., -0.005, 1.],
                [0.05, 0., 0.005, 1.],
                [0.06, 0., 0.005, 1.], // Incompatible normal within the bottom quad.
                [0.07, 0., 0.005, 1.],
            ];
            let mut normals = [[0., 0., 1., 0.]; 9];
            normals[7] = [0., 0., -1., 0.];
            normals[8] = [0.; 4];
            let input = PrimaryInput {
                positions: &positions,
                normals: &normals,
                jitter: [0.; 2],
                epsilon: 1e-6,
            };
            let texture_view = |data: &[[f32; 4]; 9]| {
                let size = wgpu::Extent3d {
                    width: 3,
                    height: 3,
                    depth_or_array_layers: 1,
                };
                let texture = device.create_texture(&wgpu::TextureDescriptor {
                    label: None,
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba32Float,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                });
                queue.write_texture(
                    texture.as_image_copy(),
                    bytemuck::cast_slice(data),
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(48),
                        rows_per_image: Some(3),
                    },
                    size,
                );
                texture.create_view(&Default::default())
            };
            let textures = [texture_view(&positions), texture_view(&normals)];
            let views = [&textures[0], &textures[1]];
            let program = AmbientProgram::new(&device, kind);
            let spatial = bounce_spatial::AmbientSpatialProgram::new(&device);
            let control = Control::new();
            let mut distinguishes_pass_count = false;
            for phase in 0..4 {
                let reference =
                    raw_ambient_visibility(&*backend, &settings, input, phase, &control).unwrap();
                let raw = program
                    .read(
                        (&device, &queue),
                        backend.inline_scene().unwrap(),
                        views,
                        &settings,
                        AmbientFrame::new(&settings, phase, input.epsilon),
                    )
                    .unwrap();
                assert_eq!(raw, reference, "{kind:?} phase {phase}");
                let shared = if phase == 1 { 1.0 } else { 0.0 };
                assert_eq!(raw, [shared, shared, 1., 0., 1., 0., 1., 0., 1.]);

                let limit = settings.hybrid.ao_radius * 0.15;
                let expected = spatial_filter(3, &input, &raw, limit);
                let twice = spatial_filter(3, &input, &expected, limit);
                distinguishes_pass_count |= expected != raw && expected != twice;
                let mut encoder = device.create_command_encoder(&Default::default());
                let encoded = program
                    .encode(
                        &device,
                        &mut encoder,
                        backend.inline_scene().unwrap(),
                        views,
                        &settings,
                        AmbientFrame::new(&settings, phase, input.epsilon),
                    )
                    .unwrap();
                let filtered =
                    spatial.encode(&device, &mut encoder, views, &encoded, [3, 3], limit);
                let actual: Vec<f32> = read_encoded((&device, &queue), encoder, &filtered).unwrap();
                assert_eq!(actual.len(), expected.len());
                assert_eq!(actual[2].to_bits(), 1.0_f32.to_bits());
                for (i, (actual, expected)) in actual.into_iter().zip(expected).enumerate() {
                    assert!(
                        (actual - expected).abs() <= 2e-6,
                        "{kind:?} phase {phase} pixel {i}: {actual} != {expected}"
                    );
                }
            }
            assert!(
                distinguishes_pass_count,
                "fixture must distinguish a single pass"
            );

            let mut live = HybridView {
                backend: Some((kind, backend)),
                ..Default::default()
            };
            settings.post.ssao_strength = 0.6;
            let mut cpu = HybridView::default();
            cpu.prepare(&snapshot, &settings, &device, &queue).unwrap();
            let gpu = AmbientGpu {
                device: &device,
                queue: &queue,
                textures: views,
            };
            let r32 = wgpu::TextureFormat::R32Float;
            let rgba32 = wgpu::TextureFormat::Rgba32Float;
            let shifted = PrimaryInput {
                jitter: [0.125, -0.125],
                ..input
            };
            let compare = |signal: AmbientSignal, expected: AmbientSignal, channels| {
                let AmbientSignal::Cpu(expected) = expected else {
                    panic!("batched visibility should remain on the CPU");
                };
                let actual = match signal {
                    AmbientSignal::Cpu(pixels) => {
                        assert_eq!(channels, 0, "expected resident visibility on {kind:?}");
                        pixels
                    }
                    AmbientSignal::Gpu(output) => {
                        assert!(channels > 0, "fallback must remain on the CPU");
                        let pixels: Vec<f32> = read_encoded(
                            (&device, &queue),
                            device.create_command_encoder(&Default::default()),
                            &output.output,
                        )
                        .unwrap();
                        assert_eq!(pixels.len(), 3 * 64);
                        let mut visibility = Vec::new();
                        for row in pixels.as_chunks::<64>().0 {
                            for pixel in row[..3 * channels].chunks_exact(channels) {
                                visibility.push(pixel[0]);
                                assert!(pixel[1..].iter().all(|v| *v == 0.));
                            }
                            assert!(row[3 * channels..].iter().all(|v| *v == 0.));
                        }
                        visibility
                    }
                };
                assert_eq!(actual[2].to_bits(), 1.0_f32.to_bits());
                assert_eq!(actual.len(), expected.len());
                for (actual, expected) in actual.into_iter().zip(expected) {
                    assert!((actual - expected).abs() <= 2e-6, "{actual} != {expected}");
                }
            };
            let mut step = |input: PrimaryInput<'_>, gpu, format, channels| {
                let actual = live
                    .ambient_visibility(&settings, input, &control, gpu, format)
                    .unwrap();
                let expected = cpu
                    .ambient_visibility(&settings, input, &control, None, format)
                    .unwrap();
                compare(actual, expected, channels);
            };
            step(input, Some(gpu), r32, 1);
            step(shifted, Some(gpu), rgba32, 4);
            step(input, Some(gpu), rgba32, 4);
            let cancelled = Control::new();
            cancelled.cancel();
            assert!(matches!(
                live.ambient_visibility(&settings, input, &cancelled, Some(gpu), r32),
                Err(RenderError::Cancelled)
            ));
            let key = input.jitter.map(f32::to_bits);
            assert_eq!(live.ao[&key].frames(), 2);
            let mut off = settings.clone();
            off.post.ssao_strength = 0.;
            assert!(matches!(
                live.ambient_visibility(&off, input, &control, Some(gpu), r32),
                Ok(AmbientSignal::Cpu(open)) if open == vec![1.0; 9]
            ));
            off.post.ssao_strength = settings.post.ssao_strength;
            off.hybrid.ao_radius = 0.;
            assert!(matches!(
                live.ambient_visibility(&off, input, &control, Some(gpu), rgba32),
                Ok(AmbientSignal::Cpu(open)) if open == vec![1.0; 9]
            ));
            assert_eq!(live.ao[&key].frames(), 2);
            for route in [None, Some(gpu)] {
                compare(
                    live.ambient_visibility(&settings, input, &control, route, r32)
                        .unwrap(),
                    cpu.ambient_visibility(&settings, input, &control, None, r32)
                        .unwrap(),
                    0,
                );
            }
            assert_eq!(live.ao[&key].frames(), 4);
            assert_eq!(live.ao[&shifted.jitter.map(f32::to_bits)].frames(), 1);
            live.reset();
            cpu.reset();
            compare(
                live.ambient_visibility(&settings, input, &control, Some(gpu), r32)
                    .unwrap(),
                cpu.ambient_visibility(&settings, input, &control, None, r32)
                    .unwrap(),
                1,
            );
            assert_eq!(live.ao[&key].frames(), 1);
        }
    }

    struct RecordingBackend(Arc<Mutex<Vec<Ray>>>);

    impl DeviceQueries for RecordingBackend {}

    impl RtBackend for RecordingBackend {
        fn update_scene(&mut self, _: &Snapshot) -> Result<(), RenderError> {
            Ok(())
        }

        fn trace(&self, rays: &[Ray]) -> Result<Vec<Option<RayHit>>, RenderError> {
            self.0.lock().unwrap().extend_from_slice(rays);
            Ok(rays
                .iter()
                .map(|ray| {
                    (ray.origin.x < 0.015).then_some(RayHit {
                        t: 0.5,
                        instance: 0,
                        triangle: 0,
                        u: 0.0,
                        v: 0.0,
                    })
                })
                .collect())
        }

        fn stats(&self) -> SceneStats {
            SceneStats::default()
        }
    }

    #[test]
    fn ao_reuses_only_compatible_representatives_in_absolute_partial_quads() {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let mut view = HybridView {
            backend: Some((
                BackendKind::Compute,
                Box::new(RecordingBackend(recorded.clone())),
            )),
            ..HybridView::default()
        };
        let mut settings = RenderSettings {
            width: 3,
            height: 3,
            ..RenderSettings::default()
        };
        settings.hybrid.ao_radius = 1.0;
        settings.post.ssao_strength = 1.0;
        let positions = [
            [0.00, 0.00, 0.00, 1.0],
            [0.01, 0.00, 0.00, 1.0], // Reuse within the same surface.
            [0.00; 4],               // No coverage at the partial right quad's origin.
            [0.02, 0.01, 0.03, 1.0], // Depth discontinuity at the same material.
            [0.03, 0.01, 0.00, 2.0], // Material boundary.
            [0.04, 0.01, 0.00, 1.0], // First covered pixel in partial right quad.
            [0.05, 0.02, 0.00, 1.0],
            [0.06, 0.02, 0.00, 1.0], // Normal discontinuity.
            [0.07, 0.02, 0.00, 1.0], // Invalid normal.
        ];
        let mut normals = [[0.0, 0.0, 1.0, 1.0]; 9];
        normals[7] = [1.0, 0.0, 0.0, 1.0];
        normals[8] = [0.0; 4];
        let epsilon = 0.000001;
        let input = PrimaryInput {
            positions: &positions,
            normals: &normals,
            jitter: [0.0; 2],
            epsilon,
        };
        let check_rays = |expected: &[usize]| {
            let rays = std::mem::take(&mut *recorded.lock().unwrap());
            assert_eq!(rays.len(), expected.len());
            for (ray, &i) in rays.iter().zip(expected.iter()) {
                let n = xyz(normals[i]);
                assert_eq!(ray.origin, xyz(positions[i]) + n * epsilon);
                assert_eq!(ray.t_max, 1.0);
                assert!(ray.direction.dot(n) > 0.0);
            }
        };

        let format = wgpu::TextureFormat::R32Float;
        let AmbientSignal::Cpu(visibility) = view
            .ambient_visibility(&settings, input, &Control::new(), None, format)
            .unwrap()
        else {
            panic!("recording backend has no inline bindings");
        };
        check_rays(&[0, 3, 4, 5, 6, 7]);
        // The full-resolution spatial filter still blends pixels 1 and 5
        // across quads; neither material nor depth/normal boundaries blend.
        assert_eq!(
            visibility,
            [0.0, 0.25, 1.0, 1.0, 1.0, 2.0 / 3.0, 1.0, 1.0, 1.0]
        );

        view.ambient_visibility(&settings, input, &Control::new(), None, format)
            .unwrap();
        check_rays(&[1, 3, 4, 5, 7, 6]);

        let cancelled = Control::new();
        cancelled.cancel();
        assert!(matches!(
            view.ambient_visibility(&settings, input, &cancelled, None, format),
            Err(RenderError::Cancelled)
        ));
        check_rays(&[]);
        assert_eq!(view.ao[&[0; 2]].frames(), 2);
    }
}
