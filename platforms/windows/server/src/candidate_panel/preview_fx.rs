//! 设置页候选预览的 GPU 子场景 compositor。真实候选面板在自己的
//! Rune Runtime/LensFx 里画到一张纹理,再在原 painter 顺序的
//! effect slot 处合成;设置页其它控件永远不进入候选材质光效。

use rune::compose::DeviceKey;
use rune::render::{CLIP_WGSL, Renderer};
use rune::{Compositor, Env, Frame, Runtime};
use rune_text::TextSystem;

use super::lens::LensFx;
use super::preview::{PanelPreview, PreviewStyle, panel_preview_view};

pub const PREVIEW_SLOT: u32 = 0x4c59_5056;

struct Cache {
    device_key: DeviceKey,
    format: wgpu::TextureFormat,
    present_format: wgpu::TextureFormat,
    srgb_blend: bool,
    style: PreviewStyle,
    logical: (f32, f32),
    dpi: f32,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    pipeline: wgpu::RenderPipeline,
    pipeline_float: Option<wgpu::RenderPipeline>,
    bind_layout: wgpu::BindGroupLayout,
    uniform: wgpu::Buffer,
    sampler: wgpu::Sampler,
    bind: wgpu::BindGroup,
    rt: Runtime<PanelPreview>,
    renderer: Renderer,
    surface: LensFx,
}

fn render_dpi(device: &wgpu::Device, logical: (f32, f32), dpi: f32) -> f32 {
    let pixels = logical.0.max(1.0) * logical.1.max(1.0) * dpi * dpi;
    let area = ((2048.0 * 1024.0) / pixels.max(1.0)).sqrt().min(1.0);
    let limit = device.limits().max_texture_dimension_2d as f32;
    let dimensions = (limit / (logical.0.max(1.0) * dpi))
        .min(limit / (logical.1.max(1.0) * dpi))
        .min(1.0);
    dpi * area.min(dimensions)
}

fn make_target(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    logical: (f32, f32),
    dpi: f32,
) -> (wgpu::Texture, wgpu::TextureView) {
    let size = (
        (logical.0 * dpi).ceil().max(1.0) as u32,
        (logical.1 * dpi).ceil().max(1.0) as u32,
    );
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("candidate-preview"),
        size: wgpu::Extent3d {
            width: size.0,
            height: size.1,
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
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    (texture, view)
}

fn make_bind(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    view: &wgpu::TextureView,
    sampler: &wgpu::Sampler,
    uniform: &wgpu::Buffer,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("candidate-preview-blit"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: uniform.as_entire_binding(),
            },
        ],
    })
}

impl Cache {
    fn new(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        device_key: DeviceKey,
        srgb_blend: bool,
        style: PreviewStyle,
        logical: (f32, f32),
        dpi: f32,
    ) -> Self {
        let child_format = if srgb_blend {
            wgpu::TextureFormat::Rgba8Unorm
        } else {
            wgpu::TextureFormat::Rgba8UnormSrgb
        };
        let (texture, view) = make_target(device, child_format, logical, dpi);
        let scene = PanelPreview::new(style, logical, dpi);
        let text = TextSystem::new(&[], ("Noto Sans SC", "Noto Sans SC"));
        let mut rt = Runtime::with_text(
            scene,
            panel_preview_view,
            logical,
            Env::new(true, dpi),
            text,
        );
        rt.set_srgb_blend(srgb_blend);
        rt.set_transparent(true);
        rt.frame(0.0);
        rt.settle_all();
        rt.frame(0.0);
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("candidate-preview-blit"),
            source: wgpu::ShaderSource::Wgsl(blit_wgsl().into()),
        });
        let bind_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("candidate-preview-blit"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("candidate-preview-blit"),
            bind_group_layouts: &[Some(&bind_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("candidate-preview-blit"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let pipeline_float = (format != wgpu::TextureFormat::Rgba16Float).then(|| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("candidate-preview-blit-float"),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: wgpu::TextureFormat::Rgba16Float,
                        blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            })
        });
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("candidate-preview-blit"),
            size: 96,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("candidate-preview-blit"),
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });
        let bind = make_bind(device, &bind_layout, &view, &sampler, &uniform);
        let mut renderer = Renderer::new(device, child_format);
        renderer.set_srgb_blend(srgb_blend);
        Self {
            device_key,
            format: child_format,
            present_format: format,
            srgb_blend,
            style,
            logical,
            dpi,
            texture,
            view,
            pipeline,
            pipeline_float,
            bind_layout,
            uniform,
            sampler,
            bind,
            rt,
            renderer,
            surface: LensFx::new(),
        }
    }
}

fn blit_wgsl() -> String {
    format!(
        "{}\n{}",
        CLIP_WGSL,
        r#"
struct Slot {
    rect: vec4<f32>,
    clip: vec4<f32>,
    fade: vec4<u32>,
    extra: vec4<f32>,
    stops: vec4<f32>,
};
@group(0) @binding(0) var tex: texture_2d<f32>;
@group(0) @binding(1) var tex_sampler: sampler;
@group(0) @binding(2) var<uniform> slot: Slot;

struct Out {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) world: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) index: u32) -> Out {
    var xy = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 0.0), vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0), vec2<f32>(1.0, 0.0), vec2<f32>(1.0, 1.0),
    );
    let uv = xy[index];
    let p = slot.rect.xy + uv * slot.rect.zw;
    let ndc = vec2<f32>(
        p.x / slot.extra.x * 2.0 - 1.0,
        1.0 - p.y / slot.extra.y * 2.0,
    );
    var out: Out;
    out.pos = vec4<f32>(ndc, 0.0, 1.0);
    out.uv = uv;
    out.world = p;
    return out;
}

@fragment
fn fs(in: Out) -> @location(0) vec4<f32> {
    let c = textureSample(tex, tex_sampler, in.uv);
    let a = clip_alpha_stops(in.world, slot.clip, slot.fade, slot.stops.xy);
    return vec4<f32>(c.rgb * a, c.a * a);
}
"#
    )
}

fn uniform_bytes(
    rect: [f32; 4],
    clip: [f32; 4],
    fade: [u32; 4],
    target: [f32; 2],
    stops: [f32; 2],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(96);
    for v in rect {
        out.extend_from_slice(&v.to_ne_bytes());
    }
    for v in clip {
        out.extend_from_slice(&v.to_ne_bytes());
    }
    for v in fade {
        out.extend_from_slice(&v.to_ne_bytes());
    }
    for v in [target[0], target[1], 0.0, 0.0] {
        out.extend_from_slice(&v.to_ne_bytes());
    }
    for v in [stops[0], stops[1], 0.0, 0.0] {
        out.extend_from_slice(&v.to_ne_bytes());
    }
    out
}

/// 设置页专用 compositor。`fetch` 从设置草稿读样式;槽位不存在时完全
/// 走 Rune 原路径,不创建子场景与 GPU 资源。
pub struct PreviewFx<S: 'static> {
    fetch: fn(&S) -> Option<PreviewStyle>,
    cache: Option<Cache>,
    drew: bool,
}

impl<S: 'static> PreviewFx<S> {
    pub fn new(fetch: fn(&S) -> Option<PreviewStyle>) -> Self {
        Self {
            fetch,
            cache: None,
            drew: false,
        }
    }

    fn invalidate(&mut self) {
        if let Some(mut cache) = self.cache.take() {
            <LensFx as Compositor<PanelPreview>>::release_gpu(&mut cache.surface);
        }
    }
}

impl<S: 'static> Compositor<S> for PreviewFx<S> {
    fn animating(&self) -> bool {
        self.cache.as_ref().is_some_and(|cache| cache.rt.animating)
    }

    fn draws_own(&self) -> bool {
        self.drew
    }

    fn release_gpu(&mut self) {
        self.invalidate();
    }

    fn render(&mut self, f: &mut Frame<'_, S>) {
        let Some(slot) = f.effect_slot(PREVIEW_SLOT) else {
            self.invalidate();
            self.drew = false;
            f.draw_ui();
            return;
        };
        let Some(style) = (self.fetch)(&f.rt.state) else {
            self.invalidate();
            self.drew = false;
            f.draw_ui();
            return;
        };
        let logical = (slot.rect[2] / slot.scale, slot.rect[3] / slot.scale);
        let dpi = render_dpi(f.device, logical, slot.scale.max(0.25));
        let key = f.device_key();
        let mut dirty = false;
        if self.cache.as_ref().is_none_or(|cache| {
            cache.device_key != key
                || cache.present_format != f.format
                || cache.srgb_blend != f.rt.srgb_blend()
        }) {
            self.invalidate();
            self.cache = Some(Cache::new(
                f.device,
                f.format,
                key,
                f.rt.srgb_blend(),
                style,
                logical,
                dpi,
            ));
            dirty = true;
        } else if let Some(cache) = &mut self.cache {
            let resized = cache.logical != logical || cache.dpi != dpi;
            if cache.style != style || resized {
                let animate = !resized && style.animates() && style.geometry_changed(&cache.style);
                cache.rt.update(|state, tx| {
                    state.reconfigure(style, logical, dpi);
                    if animate {
                        tx.animated();
                    } else {
                        tx.instant();
                    }
                });
                cache.style = style;
                cache.logical = logical;
                cache.dpi = dpi;
                if resized {
                    cache.rt.set_viewport(logical, dpi);
                    let (texture, view) = make_target(f.device, cache.format, logical, dpi);
                    cache.texture = texture;
                    cache.view = view;
                    cache.bind = make_bind(
                        f.device,
                        &cache.bind_layout,
                        &cache.view,
                        &cache.sampler,
                        &cache.uniform,
                    );
                }
                dirty = true;
            }
        }

        let Some(cache) = &mut self.cache else {
            return;
        };
        if dirty || cache.rt.animating {
            dirty |= cache.rt.frame(f.dt);
        }
        if dirty {
            cache
                .renderer
                .upload_images(f.device, f.queue, &mut cache.rt.images);
            cache.renderer.set_fade_stops(cache.rt.fade_stops());
            {
                let rt = &mut cache.rt;
                let renderer = &mut cache.renderer;
                let surface = &mut cache.surface;
                let view = &cache.view;
                let mut child = Frame {
                    device: f.device,
                    queue: f.queue,
                    encoder: f.encoder,
                    target: view,
                    format: cache.format,
                    size: (cache.texture.width(), cache.texture.height()),
                    dt: 0.0,
                    update_ms: 0.0,
                    rt,
                    ui: renderer,
                };
                surface.render(&mut child);
            }
        }

        let clear = f.rt.clear_color();
        f.ui.prepare(
            f.device,
            f.queue,
            &mut f.rt.text.atlas,
            &f.rt.instances,
            f.size,
        );
        f.ui.set_fade_stops(f.rt.fade_stops());
        self.drew = true;
        let queue = f.queue;
        f.ui.draw_with(f.encoder, f.target, clear, &mut |pass, site| {
            if site.mark != PREVIEW_SLOT {
                return;
            }
            let Some(cache) = &self.cache else {
                return;
            };
            let mut clip = site.instance.clip;
            clip[0] -= site.origin[0];
            clip[1] -= site.origin[1];
            clip[2] -= site.origin[0];
            clip[3] -= site.origin[1];
            let mut rect = site.instance.rect;
            rect[0] -= site.origin[0];
            rect[1] -= site.origin[1];
            let bytes = uniform_bytes(
                rect,
                clip,
                site.instance.fade,
                [site.size[0] as f32, site.size[1] as f32],
                site.fade_stops,
            );
            queue.write_buffer(&cache.uniform, 0, &bytes);
            let pipeline = if site.format == wgpu::TextureFormat::Rgba16Float {
                cache.pipeline_float.as_ref().unwrap_or(&cache.pipeline)
            } else {
                &cache.pipeline
            };
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &cache.bind, &[]);
            pass.draw(0..6, 0..1);
        });
    }
}
