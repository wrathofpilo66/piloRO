use std::sync::Arc;

/// 32-bit float: 16-bit depth stepped about 3 world units at the farthest outdoor zoom (decals, water edges
/// and the cell grid flickered)
pub const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

pub fn block_on<F: std::future::Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    loop {
        match future.as_mut().poll(&mut cx) {
            std::task::Poll::Ready(val) => return val,
            std::task::Poll::Pending => std::hint::spin_loop(),
        }
    }
}

pub struct RenderDevice {
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub surface: wgpu::Surface<'static>,
    pub surface_config: wgpu::SurfaceConfiguration,
    pub surface_format: wgpu::TextureFormat,
    pub scene_format: wgpu::TextureFormat,
    pub depth_texture: wgpu::Texture,
    pub depth_view: wgpu::TextureView,
}

impl RenderDevice {
    pub async fn new(window: Arc<winit::window::Window>) -> Self {
        let (instance, surface, adapter) = Self::request_adapter(window.clone()).await;

        let mut required_limits = wgpu::Limits::default().using_resolution(adapter.limits());
        // Mali-G52 and other mobile GPUs only allow 4 color attachments; requesting 8
        // (the wgpu default) panics device creation on those adapters. Cap to what the
        // adapter supports.
        required_limits.max_color_attachments = required_limits
            .max_color_attachments
            .min(adapter.limits().max_color_attachments);
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("nostalre-client"),
                // nothing needs adapter-specific format features: validation follows the portable rules
                required_features: wgpu::Features::empty(),
                required_limits,
                memory_hints: wgpu::MemoryHints::Performance,
                ..Default::default()
            })
            .await
            .unwrap();
        tracing::info!("wgpu device created ({})", device.limits().max_texture_dimension_1d);

        let size = window.inner_size();
        let surface_caps = surface.get_capabilities(&adapter);
        // The scene draws through a plain (non-sRGB) view of an sRGB swapchain. Drivers without
        // VK_KHR_swapchain_mutable_format (Adreno on Android) cannot add that view: they get a plain
        // swapchain instead, which leaves the scene's pixels unchanged.
        let srgb_swapchain = adapter
            .get_downlevel_capabilities()
            .flags
            .contains(wgpu::DownlevelFlags::SURFACE_VIEW_FORMATS);
        // 8-bit RGBA/BGRA first: a driver may list a float or 10-bit format before them
        let eight_bit = |f: &wgpu::TextureFormat| {
            matches!(
                f.remove_srgb_suffix(),
                wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Bgra8Unorm
            )
        };
        let surface_format = surface_caps
            .formats
            .iter()
            .copied()
            .find(|f| eight_bit(f) && f.is_srgb() == srgb_swapchain)
            .or_else(|| {
                surface_caps
                    .formats
                    .iter()
                    .copied()
                    .find(|f| f.is_srgb() == srgb_swapchain)
            })
            .or_else(|| surface_caps.formats.first().copied())
            .unwrap_or(wgpu::TextureFormat::Bgra8UnormSrgb);
        let scene_format = surface_format.remove_srgb_suffix();

        // Android: vsync, so the frame pacing caps it at 60 (Mailbox draws frames nobody sees: heat, battery); the
        // handheld profile too (iOS has no Mailbox; the Deck: Mailbox kept a core busy at the login screen)
        let present_mode = if !cfg!(target_os = "android")
            && !nostalre_resources::platform::handheld()
            && surface_caps
                .present_modes
                .contains(&wgpu::PresentMode::Mailbox)
        {
            wgpu::PresentMode::Mailbox
        } else {
            wgpu::PresentMode::Fifo
        };

        // HD water copies the finished opaque frame out of the swapchain image to refract it
        let scene_copy = surface_caps.usages.contains(wgpu::TextureUsages::COPY_SRC);
        let surface_config = wgpu::SurfaceConfiguration {
            usage: if scene_copy {
                wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC
            } else {
                wgpu::TextureUsages::RENDER_ATTACHMENT
            },
            format: surface_format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode,
            // the scene leaves alpha below 1 in places: a compositor that blends would show through it
            alpha_mode: if surface_caps
                .alpha_modes
                .contains(&wgpu::CompositeAlphaMode::Opaque)
            {
                wgpu::CompositeAlphaMode::Opaque
            } else {
                wgpu::CompositeAlphaMode::Auto
            },
            desired_maximum_frame_latency: 2,
            view_formats: if scene_format == surface_format {
                vec![]
            } else {
                vec![scene_format]
            },
        };
        surface.configure(&device, &surface_config);
        tracing::info!(
            "swapchain configured: {}x{} format={:?} present_mode={:?}",
            surface_config.width,
            surface_config.height,
            surface_format,
            present_mode
        );

        let (depth_texture, depth_view) =
            Self::create_depth_texture(&device, surface_config.width, surface_config.height);
        tracing::info!("depth texture created: {:?}", DEPTH_FORMAT);

        Self {
            instance,
            adapter,
            device,
            queue,
            surface,
            surface_config,
            surface_format,
            scene_format,
            depth_texture,
            depth_view,
        }
    }

    /// Pick a Vulkan adapter, but fall back to OpenGL ES on Android Mali GPUs
    /// (Mali's Vulkan tile-buffer depth/alpha-blending makes alpha-blended
    /// billboard sprites flicker in and out) or whenever Vulkan cannot produce
    /// an adapter at all.
    async fn request_adapter(
        window: Arc<winit::window::Window>,
    ) -> (wgpu::Instance, wgpu::Surface<'static>, wgpu::Adapter) {
        let make = |backends: wgpu::Backends| {
            let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
                backends,
                flags: wgpu::InstanceFlags::from_build_config().with_env(),
                ..Default::default()
            });
            let surface = instance.create_surface(window.clone()).unwrap();
            (instance, surface)
        };

        // First choice: Vulkan (all backends). On Android this may resolve to
        // Vulkan; if it cannot, or the adapter is a Mali GPU, fall back to GL.
        let (instance, surface) = make(wgpu::Backends::all().with_env());
        let adapter_result = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
            })
            .await;

        let adapter = match adapter_result {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!("Vulkan adapter request failed ({e}): falling back to OpenGL ES");
                let (instance, surface) = make(wgpu::Backends::GL);
                let adapter = instance
                    .request_adapter(&wgpu::RequestAdapterOptions {
                        power_preference: wgpu::PowerPreference::HighPerformance,
                        compatible_surface: Some(&surface),
                        force_fallback_adapter: false,
                    })
                    .await
                    .unwrap_or_else(|e| panic!("no OpenGL ES adapter either: {e}"));
                let info = adapter.get_info();
                tracing::info!("GPU (GL fallback): {} ({:?})", info.name, info.backend);
                return (instance, surface, adapter);
            }
        };

        let info = adapter.get_info();
        // On Android, Vulkan's tile-buffer depth/alpha-blending makes alpha-blended
        // billboard sprites flicker in town (NPCs, players, signs overlapping buildings).
        // Fall back to OpenGL ES for any Vulkan adapter on Android, not just Mali-by-name,
        // since some drivers report the adapter under a different string.
        let android_vulkan = cfg!(target_os = "android") && info.backend == wgpu::Backend::Vulkan;
        if android_vulkan {
            tracing::warn!(
                "Android Vulkan adapter '{}': falling back to OpenGL ES (sprite flicker workaround)",
                info.name
            );
            let (instance, surface) = make(wgpu::Backends::GL);
            let adapter = instance
                .request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    compatible_surface: Some(&surface),
                    force_fallback_adapter: false,
                })
                .await
                .unwrap_or_else(|e| panic!("no OpenGL ES adapter either: {e}"));
            let info = adapter.get_info();
            tracing::info!("GPU (Vulkan->GL fallback): {} ({:?})", info.name, info.backend);
            return (instance, surface, adapter);
        }

        tracing::info!("GPU: {} ({:?})", info.name, info.backend);
        (instance, surface, adapter)
    }

    pub(crate) fn create_depth_texture(
        device: &wgpu::Device,
        width: u32,
        height: u32,
    ) -> (wgpu::Texture, wgpu::TextureView) {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("depth"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: DEPTH_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        (texture, view)
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.surface_config.width = width;
        self.surface_config.height = height;
        self.surface.configure(&self.device, &self.surface_config);
        let (depth_texture, depth_view) = Self::create_depth_texture(&self.device, width, height);
        self.depth_texture = depth_texture;
        self.depth_view = depth_view;
    }

    /// d22 (iOS TV mode): a surface on a UIKit view of another window (the external display's), from its pointer;
    /// none when wgpu cannot make one
    ///
    /// # Safety
    /// `view` is a live `UIView` whose layer is a `CAMetalLayer`, kept alive while the surface is
    pub unsafe fn surface_for_uiview(&self, view: *mut std::ffi::c_void) -> Option<wgpu::Surface<'static>> {
        use wgpu::rwh::{RawDisplayHandle, RawWindowHandle, UiKitDisplayHandle, UiKitWindowHandle};
        let view = std::ptr::NonNull::new(view)?;
        let target = wgpu::SurfaceTargetUnsafe::RawHandle {
            raw_display_handle: RawDisplayHandle::UiKit(UiKitDisplayHandle::new()),
            raw_window_handle: RawWindowHandle::UiKit(UiKitWindowHandle::new(view)),
        };
        match unsafe { self.instance.create_surface_unsafe(target) } {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::error!("tv: no surface on the external view: {e}");
                None
            }
        }
    }

    /// A new surface for `window`, whose native window changed (Android destroys it when the app leaves the
    /// screen and makes a new one when it comes back).
    pub fn recreate_surface(&mut self, window: Arc<winit::window::Window>) {
        self.surface = self.instance.create_surface(window.clone()).unwrap();
        let size = window.inner_size();
        self.resize(size.width.max(1), size.height.max(1));
    }

    /// Whether the swapchain image can be copied from (HD water's refraction).
    pub fn scene_copy_supported(&self) -> bool {
        self.surface_config
            .usage
            .contains(wgpu::TextureUsages::COPY_SRC)
    }

    pub fn reconfigure_surface(&self) {
        self.surface.configure(&self.device, &self.surface_config);
    }
}
