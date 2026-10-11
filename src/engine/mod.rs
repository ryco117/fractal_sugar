/*
    fractal_sugar - An experimental audio visualizer combining fractals and particle simulations.
    Copyright (C) 2022,2023  Ryan Andersen

    This program is free software: you can redistribute it and/or modify
    it under the terms of the GNU General Public License as published by
    the Free Software Foundation, either version 3 of the License, or
    (at your option) any later version.

    This program is distributed in the hope that it will be useful,
    but WITHOUT ANY WARRANTY; without even the implied warranty of
    MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
    GNU General Public License for more details.

    You should have received a copy of the GNU General Public License
    along with this program.  If not, see <https://www.gnu.org/licenses/>.
*/

use std::sync::Arc;

use vulkano::buffer::allocator::SubbufferAllocatorCreateInfo;
use vulkano::buffer::BufferUsage;
use vulkano::buffer::{allocator::SubbufferAllocator, Buffer, BufferCreateInfo, Subbuffer};
use vulkano::command_buffer::allocator::{
    StandardCommandBufferAllocator, StandardCommandBufferAllocatorCreateInfo,
};
use vulkano::command_buffer::SecondaryAutoCommandBuffer;
use vulkano::descriptor_set::allocator::{
    StandardDescriptorSetAllocator, StandardDescriptorSetAllocatorCreateInfo,
};
use vulkano::descriptor_set::DescriptorSet;
use vulkano::device::{Device, Queue};
use vulkano::image::view::ImageView;
use vulkano::image::{Image, ImageCreateInfo, ImageUsage};
use vulkano::instance::{Instance, InstanceCreateInfo};
use vulkano::memory::allocator::{AllocationCreateInfo, MemoryTypeFilter, StandardMemoryAllocator};
use vulkano::pipeline::graphics::viewport::Viewport;
use vulkano::pipeline::{ComputePipeline, GraphicsPipeline};
use vulkano::render_pass::{Framebuffer, FramebufferCreateInfo, RenderPass, Subpass};
use vulkano::swapchain::{PresentMode, Surface, Swapchain};
use vulkano::sync::GpuFuture;
use vulkano::{Validated, VulkanError};
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event_loop::EventLoop;
use winit::window::{Fullscreen, Icon, Window, WindowAttributes};

pub mod core;
mod object;
pub mod pipeline;
pub mod renderer;
mod vertex;

use self::core::{EngineSwapchain, RecreateSwapchainResult, WindowSurface};
use crate::app_config::{AppConfig, Scheme};
pub use object::{
    ConfigConstants, FractalPushConstants, ParticleComputePushConstants,
    ParticleVertexPushConstants, RuntimeConstants,
};
use object::{Fractal, Particles};

const DEFAULT_WIDTH: u32 = 800;
const DEFAULT_HEIGHT: u32 = 450;
const DEBUG_VULKAN: bool = false;

pub struct DrawData {
    pub particle_data: Option<(
        object::ParticleComputePushConstants,
        object::ParticleVertexPushConstants,
    )>,
    pub fractal_data: object::FractalPushConstants,
}

pub struct Allocators {
    memory: Arc<StandardMemoryAllocator>,
    descriptor_set: Arc<StandardDescriptorSetAllocator>,
    command_buffer: Arc<StandardCommandBufferAllocator>,
    uniform_buffer: SubbufferAllocator,
}

pub struct Engine {
    allocators: Allocators,
    app_constants: Subbuffer<ConfigConstants>,
    runtime_constants: Subbuffer<RuntimeConstants>,

    device: Arc<Device>,
    fractal: Fractal,
    framebuffers: Vec<Arc<Framebuffer>>,
    particles: Particles,
    queue: Arc<Queue>,
    render_pass: Arc<RenderPass>,
    surface: Arc<Surface>,
    swapchain: EngineSwapchain,
    viewport: Viewport,
}

impl Engine {
    pub fn new(
        event_loop: &EventLoop<()>,
        app_config: &AppConfig,
        runtime_constants: crate::RuntimeConstants,
        icon: Option<Icon>,
    ) -> Self {
        // Create the window! Set some basic properties and construct the result.
        #[allow(deprecated)]
        let window = event_loop
            .create_window(
                WindowAttributes::default()
                    .with_inner_size(LogicalSize::new(DEFAULT_WIDTH, DEFAULT_HEIGHT))
                    .with_title("fractal_sugar")
                    .with_window_icon(icon)
                    .with_fullscreen(if app_config.launch_fullscreen {
                        Some(Fullscreen::Borderless(None))
                    } else {
                        None
                    }),
            )
            .expect("Failed to create window");

        // Create instance with extensions required for windowing (and optional debugging layers).
        let instance = {
            let library =
                vulkano::VulkanLibrary::new().expect("Could not determine Vulkan library to use.");
            let enabled_extensions = Surface::required_extensions(event_loop)
                .expect("Failed to determine required extensions for the surface");
            Instance::new(
                library,
                InstanceCreateInfo {
                    enabled_extensions,
                    enabled_layers: if DEBUG_VULKAN {
                        vec!["VK_LAYER_KHRONOS_validation".to_owned()]
                    } else {
                        vec![]
                    },
                    ..Default::default()
                },
            )
            .expect("Failed to create Vulkan instance")
        };

        let surface = Surface::from_window(instance.clone(), window.into()).unwrap();

        // Fetch device resources based on what is available to the system
        let (physical_device, device, queue) = core::select_hardware(&instance, &surface);

        // Create a memory allocator for VRAM management
        let allocators = Allocators::new_default(&device);

        // Create swapchain and associated image buffers from the relevant parameters
        let engine_swapchain = EngineSwapchain::new(
            &physical_device,
            &device,
            surface.clone(),
            PresentMode::Fifo,
        );
        let image_format = engine_swapchain.swapchain().image_format();

        // Before creating descriptor sets and other buffers, allocate app-constants buffer
        let config_constants = {
            let constants = app_config.into();
            let buffer = allocators
                .uniform_buffer
                .allocate_sized::<ConfigConstants>()
                .expect("Allocation of config constants buffer failed");
            *buffer
                .write()
                .expect("Initialization of config constants failed") = constants;
            buffer
        };

        let render_pass = create_app_render_pass(&device, image_format);

        // Define our 2D viewspace (with normalized depth).
        let dimensions = surface.window().inner_size();
        let viewport = Viewport {
            offset: [0., 0.],
            extent: dimensions.into(),
            depth_range: 0.0..=1.,
        };

        let runtime_constants = {
            let buffer = allocators
                .uniform_buffer
                .allocate_sized::<RuntimeConstants>()
                .expect("Allocation of runtime constants buffer failed");
            *buffer
                .write()
                .expect("Initialization of runtime constants failed") = runtime_constants
                .to_engine_constants(dimensions.width as f32 / dimensions.height as f32);
            buffer
        };

        // Create our "objects"™️.
        let fractal = Fractal::new(&device, &render_pass, viewport.clone());
        let particles = Particles::new(
            &allocators,
            &queue,
            &render_pass,
            viewport.clone(),
            app_config,
            config_constants.clone(),
            runtime_constants.clone(),
        );

        // Create a framebuffer to store results of render pass.
        let framebuffers = create_framebuffers(
            &allocators.memory,
            &render_pass,
            dimensions.into(),
            engine_swapchain.images(),
            image_format,
        );

        // Construct new Engine
        Self {
            allocators,
            app_constants: config_constants,
            runtime_constants,

            device,
            fractal,
            framebuffers,
            particles,
            queue,
            render_pass,
            surface,
            swapchain: engine_swapchain,
            viewport,
        }
    }

    // Recreate swapchain and necessary follow-up structures (often for window resizing)
    pub fn recreate_swapchain(
        &mut self,
        dimensions: PhysicalSize<u32>,
        window_resized: bool,
    ) -> RecreateSwapchainResult {
        if dimensions.width == 0 || dimensions.height == 0 {
            // Empty window detected, skipping swapchain recreation.
            // Vulkan panics if either dimensions are zero, bail here instead
            return RecreateSwapchainResult::ExtentNotSupported;
        }

        // Create new swapchain from the previous, specifying the new window size.
        match self.swapchain.recreate(dimensions) {
            // Continue logic
            RecreateSwapchainResult::Ok => {}

            // Return that swapchain could not be recreated (often due to a resizing error)
            RecreateSwapchainResult::ExtentNotSupported => {
                return RecreateSwapchainResult::ExtentNotSupported
            }
        }

        // Framebuffer is tied to the swapchain images, must recreate as well
        self.framebuffers = create_framebuffers(
            &self.allocators.memory,
            &self.render_pass,
            dimensions.into(),
            self.swapchain.images(),
            self.swapchain.image_format(),
        );

        // If caller indicates a resize has prompted this call then adjust viewport and fixed-view pipeline
        if window_resized {
            self.viewport.extent = dimensions.into();

            // Since pipeline specifies viewport is fixed, entire pipeline needs to be reconstructed to account for size change
            self.particles.graphics_pipeline = pipeline::create_particle(
                self.device.clone(),
                &self.particles.vert_shader,
                &self.particles.frag_shader,
                Subpass::from(self.render_pass.clone(), 0).unwrap(),
                self.viewport.clone(),
            );
            self.fractal.pipeline = pipeline::create_fractal(
                self.device.clone(),
                &self.fractal.vert_shader,
                &self.fractal.frag_shader,
                Subpass::from(self.render_pass.clone(), 1).unwrap(),
                self.viewport.clone(),
            );

            // Update runtime constants to reflect new aspect ratio
            self.runtime_constants.write().unwrap().aspect_ratio =
                self.viewport.extent[0] / self.viewport.extent[1];
        }

        // Recreated swapchain and necessary follow-up structures without error
        RecreateSwapchainResult::Ok
    }

    // Use given push constants and synchronization-primitives to render next frame in swapchain.
    // Returns whether a swapchain recreation was deemed necessary
    pub fn render(
        &mut self,
        draw_data: &DrawData,
        gui_command_buffer: Option<Arc<SecondaryAutoCommandBuffer>>,
        screenshot_buffer: Option<Subbuffer<[u8]>>,
    ) -> Result<(Box<dyn GpuFuture>, bool), Validated<VulkanError>> {
        // Acquire the index of the next image we should render to in this swapchain
        let core::AcquiredImageData {
            image_index,
            suboptimal,
            acquire_future,
        } = self.swapchain.acquire_next_image()?;

        // Create a one-time-submit command buffer for this frame
        let colored_sugar_commands = {
            let framebuffer = self.framebuffers[image_index as usize].clone();
            renderer::create_render_commands(
                self,
                &framebuffer,
                draw_data,
                gui_command_buffer,
                screenshot_buffer,
            )
        };

        // Create synchronization future for rendering the current frame.
        // Signal a semaphore after execution so that `then_swapchain_present` (called in
        // `present()`) can wait on it — without this, `PresentFuture::build_submission` receives
        // a `CommandBuffer` builder, flushes it without a signal semaphore, and passes empty
        // wait-semaphores to `vkQueuePresentKHR`, causing SYNC-HAZARD-PRESENT-AFTER-WRITE.
        let future = acquire_future
            // Execute the one-time command buffer
            .then_execute(self.queue.clone(), colored_sugar_commands)
            .unwrap()
            // Signal a semaphore so the present can wait for render completion.
            .then_signal_semaphore()
            .boxed();

        Ok((future, suboptimal))
    }

    pub fn present(&mut self, future: Box<dyn GpuFuture>) -> bool {
        self.swapchain.present(&self.queue, future)
    }

    pub fn update_color_scheme(&mut self, scheme: Scheme) {
        self.particles.update_color_scheme(scheme);
    }

    pub fn update_app_constants(&mut self, config_constants: ConfigConstants) {
        *self
            .app_constants
            .write()
            .expect("Failed to update config constants") = config_constants;
    }

    // Engine getters
    pub fn app_constants(&self) -> &Subbuffer<ConfigConstants> {
        &self.app_constants
    }
    pub fn compute_descriptor_set(&self) -> &Arc<DescriptorSet> {
        &self.particles.compute_descriptor_set
    }
    pub fn compute_pipeline(&self) -> &Arc<ComputePipeline> {
        &self.particles.compute_pipeline
    }
    pub fn descriptor_pool(&self) -> &Arc<StandardDescriptorSetAllocator> {
        &self.allocators.descriptor_set
    }
    pub fn fractal_pipeline(&self) -> &Arc<GraphicsPipeline> {
        &self.fractal.pipeline
    }
    pub fn gui_pass(&self) -> Subpass {
        Subpass::from(self.render_pass.clone(), 2).unwrap()
    }
    pub fn particle_descriptor_set(&self) -> &Arc<DescriptorSet> {
        &self.particles.graphics_descriptor_set
    }
    pub fn particle_pipeline(&self) -> &Arc<GraphicsPipeline> {
        &self.particles.graphics_pipeline
    }
    pub fn queue(&self) -> &Arc<Queue> {
        &self.queue
    }
    pub fn runtime_constants_mut(&mut self) -> &mut Subbuffer<RuntimeConstants> {
        &mut self.runtime_constants
    }
    pub fn surface(&self) -> &Arc<Surface> {
        &self.surface
    }
    pub fn swapchain(&self) -> &Arc<Swapchain> {
        self.swapchain.swapchain()
    }
    pub fn particle_count(&self) -> u64 {
        self.particles.vertex_buffers.vertex.len()
    }
    pub fn window(&self) -> &Window {
        self.surface.window()
    }

    /// Allocate a host-visible staging buffer large enough to hold one full swapchain image.
    /// After the GPU finishes writing (i.e. after `present()` returns), the buffer can be read.
    pub fn allocate_screenshot_buffer(&self) -> Subbuffer<[u8]> {
        let [width, height] = self.swapchain().image_extent();
        let bytes_per_pixel = 4u64; // All supported formats are 4 bytes per pixel (RGBA/BGRA)
        let size = u64::from(width) * u64::from(height) * bytes_per_pixel;

        Buffer::new_slice::<u8>(
            self.allocators.memory.clone(),
            BufferCreateInfo {
                usage: BufferUsage::TRANSFER_DST,
                ..Default::default()
            },
            AllocationCreateInfo {
                memory_type_filter: MemoryTypeFilter::PREFER_HOST
                    | MemoryTypeFilter::HOST_RANDOM_ACCESS,
                ..Default::default()
            },
            size,
        )
        .expect("Failed to allocate screenshot staging buffer")
    }
}

// Helper for (re)creating framebuffers
fn create_framebuffers(
    memory_allocator: &Arc<StandardMemoryAllocator>,
    render_pass: &Arc<RenderPass>,
    dimensions: [u32; 2],
    images: &[Arc<Image>],
    image_format: vulkano::format::Format,
) -> Vec<Arc<Framebuffer>> {
    let dimensions = [dimensions[0], dimensions[1], 1];
    images
        .iter()
        .map(|image| {
            // To interact with image buffers or framebuffers from shaders we create a view defining how the image will be used.
            // This view, which belongs to the swapchain, will be the destination (i.e. fractal) view
            let view = ImageView::new_default(image.clone()).unwrap();

            // Create image attachment for MSAA particles.
            // It is transient but cannot be used as an input
            let msaa_view = ImageView::new_default(
                Image::new(
                    memory_allocator.clone(),
                    ImageCreateInfo {
                        format: image_format,
                        extent: dimensions,
                        samples: vulkano::image::SampleCount::Sample8,
                        usage: ImageUsage::COLOR_ATTACHMENT | ImageUsage::TRANSIENT_ATTACHMENT,
                        ..Default::default()
                    },
                    AllocationCreateInfo::default(),
                )
                .unwrap(),
            )
            .unwrap();

            // Create image attachment for resolved particles.
            // It is transient and will be used as an input to a later pass
            let particle_view = ImageView::new_default(
                Image::new(
                    memory_allocator.clone(),
                    ImageCreateInfo {
                        format: image_format,
                        extent: dimensions,
                        usage: ImageUsage::COLOR_ATTACHMENT
                            | ImageUsage::INPUT_ATTACHMENT
                            | ImageUsage::TRANSFER_DST,
                        ..Default::default()
                    },
                    AllocationCreateInfo::default(),
                )
                .unwrap(),
            )
            .unwrap();

            // Create an attachement for the particle's depth buffer
            let particle_depth = ImageView::new_default(
                Image::new(
                    memory_allocator.clone(),
                    ImageCreateInfo {
                        format: vulkano::format::Format::D16_UNORM,
                        extent: dimensions,
                        samples: vulkano::image::SampleCount::Sample8,
                        usage: ImageUsage::DEPTH_STENCIL_ATTACHMENT
                            | ImageUsage::INPUT_ATTACHMENT
                            | ImageUsage::TRANSIENT_ATTACHMENT,
                        ..Default::default()
                    },
                    AllocationCreateInfo::default(),
                )
                .unwrap(),
            )
            .unwrap();

            // Create framebuffer specifying underlying renderpass and image attachments.
            Framebuffer::new(
                render_pass.clone(),
                FramebufferCreateInfo {
                    attachments: vec![msaa_view, particle_view, particle_depth, view], // Must add specified attachments in order
                    ..Default::default()
                },
            )
            .unwrap()
        })
        .collect()
}

// Helper for initializing the app render pass.
fn create_app_render_pass(
    device: &Arc<Device>,
    image_format: vulkano::format::Format,
) -> Arc<RenderPass> {
    vulkano::ordered_passes_renderpass!(
        device.clone(),
        attachments: {
            // The first framebuffer attachment is the intermediary image
            intermediary: {
                format: image_format,
                samples: 8, // MSAA for smooth particles. Must be resolved to non-sampled image for presentation
                load_op: Clear,
                store_op: DontCare,
            },

            particle_color: {
                format: image_format, // Use swapchain's format since we are writing to its buffers
                samples: 1,
                load_op: DontCare, // Resolve does not need destination image to be cleared
                store_op: DontCare,
            },

            particle_depth: {
                format: vulkano::format::Format::D16_UNORM,
                samples: 8, // Must match sample count of color
                load_op: Clear,
                store_op: DontCare,
            },

            fractal_color: {
                format: image_format, // Use swapchain's format since we are writing to its buffers
                samples: 1, // No MSAA necessary when rendering a single quad with shaders ;)
                load_op: DontCare,
                store_op: Store,
            }
        },
        passes: [
            // Particles pass
            {
                color: [intermediary],
                // The `resolve` array here must contain either zero entries (if you don't use
                // multisampling), or one entry per color attachment. At the end of the pass, each
                // color attachment will be *resolved* into the given image. In other words, here, at
                // the end of the pass, the `intermediary` attachment will be copied to the attachment
                // named `particle_color`.
                color_resolve: [particle_color],
                depth_stencil: {particle_depth},
                input: [],
            },

            // Fractal pass
            {
                color: [fractal_color],
                depth_stencil: {},
                input: [particle_color, particle_depth]
            },

            // GUI pass
            { color: [fractal_color], depth_stencil: {}, input: [] }
        ]
    )
    .unwrap()
}

impl From<&AppConfig> for ConfigConstants {
    fn from(config: &AppConfig) -> Self {
        Self {
            max_speed: config.max_speed,
            particle_count: config.particle_count as f32,
            spring_coefficient: config.spring_coefficient,
            friction_scale: config.friction_scale,
            point_size: config.point_size,
            hide_stationary_particles: u32::from(config.hide_stationary_particles),
            disable_background: u32::from(config.disable_background),
            audio_scale: config.audio_scale,
            vertical_fov: config.vertical_fov,
        }
    }
}

impl Allocators {
    #[allow(clippy::default_trait_access)]
    fn new_default(device: &Arc<Device>) -> Self {
        let memory = Arc::new(StandardMemoryAllocator::new_default(device.clone()));

        // Create an allocation pool for uniform buffers.
        let uniform_buffer = SubbufferAllocator::new(
            memory.clone(),
            SubbufferAllocatorCreateInfo {
                buffer_usage: BufferUsage::UNIFORM_BUFFER,
                memory_type_filter: MemoryTypeFilter::HOST_SEQUENTIAL_WRITE,
                ..Default::default()
            },
        );

        Self {
            memory,
            descriptor_set: Arc::new(StandardDescriptorSetAllocator::new(
                device.clone(),
                StandardDescriptorSetAllocatorCreateInfo::default(),
            )),
            command_buffer: Arc::new(StandardCommandBufferAllocator::new(
                device.clone(),
                StandardCommandBufferAllocatorCreateInfo::default(),
            )),
            uniform_buffer,
        }
    }
}
