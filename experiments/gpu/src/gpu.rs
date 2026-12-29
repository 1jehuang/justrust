//! One private Vulkan queue per job. Each dispatch sees exactly its input and
//! output ranges. Batch all the tables and instruction selection into a single
//! submission and a single readback. Only `bench` reuses storage, for one input.
use crate::const_eval::Table;
use crate::ir::Program;
use crate::{Output, verify};
use anyhow::{Context, Result, ensure};
use pollster::block_on;
use std::borrow::Borrow;
use std::{ops::Range, sync::mpsc, time::Duration};
use wgpu::{Buffer, BufferUsages as Usage, ComputePipeline, Device};

const CAP: usize = 8 * 1024 * 1024;
const ALIGN: usize = 256;

pub struct Gpu {
    pub name: String,
    device: Device,
    queue: wgpu::Queue,
    constants: ComputePipeline,
    encode: ComputePipeline,
    input: Buffer,
    output: Buffer,
    staging: Buffer,
}

struct Dispatch<'a> {
    pipeline: &'a ComputePipeline,
    source: Range<usize>,
    dest: Range<usize>,
    lanes: u32,
}

#[derive(Default)]
struct Batch<'a> {
    upload: Vec<u8>,
    output_size: usize,
    dispatches: Vec<Dispatch<'a>>,
}

impl<'a> Batch<'a> {
    fn add(
        &mut self,
        pipeline: &'a ComputePipeline,
        bytes: &[u8],
        lanes: usize,
        stride: usize,
    ) -> Result<()> {
        let start = self.upload.len().next_multiple_of(ALIGN);
        let out = self.output_size.next_multiple_of(ALIGN);
        ensure!(
            lanes > 0 && lanes <= 262_144 && !bytes.is_empty() && bytes.len().is_multiple_of(4),
            "invalid dispatch"
        );
        ensure!(
            start + bytes.len() <= CAP && out + stride * lanes <= CAP,
            "GPU batch too large"
        );
        self.upload.resize(start, 0);
        self.upload.extend_from_slice(bytes);
        self.output_size = out + stride * lanes;
        self.dispatches.push(Dispatch {
            pipeline,
            source: start..self.upload.len(),
            dest: out..self.output_size,
            lanes: lanes as u32,
        });
        Ok(())
    }
}

fn kernel(device: &Device, label: &'static str, source: &'static str) -> ComputePipeline {
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some(label),
        module: &module,
        entry_point: Some("main"),
        layout: None,
        compilation_options: Default::default(),
        cache: None,
    })
}

fn binding<'a>(binding: u32, buffer: &'a Buffer, range: &Range<usize>) -> wgpu::BindGroupEntry<'a> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
            buffer,
            offset: range.start as u64,
            size: wgpu::BufferSize::new(range.len() as u64),
        }),
    }
}

impl Gpu {
    pub fn open() -> Result<Self> {
        // Catch accidentally launching the artifact instead of `./run`. These
        // checks are not an attestation. Isolation comes from the launcher and
        // only an operator-owned test process may have the render node.
        let status = std::fs::read_to_string("/proc/self/status")?;
        let net = std::fs::read_to_string("/proc/self/net/dev")?;
        ensure!(
            std::env::current_exe()? == std::path::Path::new("/jr-gpu")
                && status.lines().any(|s| s == "NoNewPrivs:\t1")
                && status.lines().any(|s| s == "CapEff:\t0000000000000000")
                && net
                    .lines()
                    .skip(2)
                    .all(|s| s.trim_start().starts_with("lo:"))
                && !std::path::Path::new("/home").try_exists()?
                && !std::path::Path::new("/dev/dri/card0").try_exists()?,
            "expected isolated hardware runner, use ./run"
        );
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = wgpu::Backends::VULKAN;
        let instance = wgpu::Instance::new(desc);
        let adapter = block_on(instance.enumerate_adapters(wgpu::Backends::VULKAN))
            .into_iter()
            .find(|a| {
                matches!(
                    a.get_info().device_type,
                    wgpu::DeviceType::IntegratedGpu | wgpu::DeviceType::DiscreteGpu
                )
            })
            .context("no hardware Vulkan adapter (software fallback disabled)")?;
        let info = adapter.get_info();
        let name = format!(
            "{} ({:?}, {} {})",
            info.name, info.device_type, info.driver, info.driver_info
        );
        let (device, queue) = block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))?;
        let buffer = |label, usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                usage,
                size: CAP as u64,
                mapped_at_creation: false,
            })
        };
        Ok(Self {
            name,
            constants: kernel(
                &device,
                "parallel const evaluation",
                include_str!("const_eval.wgsl"),
            ),
            encode: kernel(
                &device,
                "x86 instruction selection",
                include_str!("encode.wgsl"),
            ),
            input: buffer("compiler IR", Usage::STORAGE | Usage::COPY_DST),
            output: buffer(
                "compiler output",
                Usage::STORAGE | Usage::COPY_SRC | Usage::COPY_DST,
            ),
            staging: buffer("readback", Usage::MAP_READ | Usage::COPY_DST),
            device,
            queue,
        })
    }

    fn submit(&self, batch: &Batch<'_>) -> wgpu::SubmissionIndex {
        let bytes = batch.output_size as u64;
        self.queue.write_buffer(&self.input, 0, &batch.upload);
        let mut encoder = self.device.create_command_encoder(&Default::default());
        // Do not let an incomplete dispatch reuse an earlier result.
        encoder.clear_buffer(&self.output, 0, Some(bytes));
        {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            for d in &batch.dispatches {
                let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: None,
                    layout: &d.pipeline.get_bind_group_layout(0),
                    entries: &[
                        binding(0, &self.input, &d.source),
                        binding(1, &self.output, &d.dest),
                    ],
                });
                pass.set_pipeline(d.pipeline);
                pass.set_bind_group(0, &group, &[]);
                pass.dispatch_workgroups(d.lanes.div_ceil(64), 1, 1);
            }
        }
        encoder.copy_buffer_to_buffer(&self.output, 0, &self.staging, 0, bytes);
        self.queue.submit([encoder.finish()])
    }

    fn readback(&self, submission: wgpu::SubmissionIndex, bytes: u64) -> Result<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.staging
            .slice(..bytes)
            .map_async(wgpu::MapMode::Read, move |r| {
                let _ = tx.send(r);
            });
        self.device.poll(wgpu::PollType::Wait {
            submission_index: Some(submission),
            timeout: Some(Duration::from_secs(2)),
        })?;
        rx.recv_timeout(Duration::from_secs(1))??;
        Ok(())
    }

    /// Submit first so the independent CPU oracle and the Vulkan queue run
    /// concurrently. The benchmark can borrow a precomputed oracle. No path
    /// returns unvalidated machine code or constants.
    pub fn compile<R: Borrow<Output>>(
        &mut self,
        p: &Program,
        tables: &[Table],
        oracle: impl FnOnce() -> Result<R>,
    ) -> Result<Output> {
        let mut batch = Batch::default();
        let code: Vec<_> = p.code.iter().map(|i| [i.op as u32, i.a, i.b, 0]).collect();
        batch.add(&self.encode, bytemuck::cast_slice(&code), code.len(), 16)?;
        for t in tables {
            let packet = t.packet(&p.data)?;
            batch.add(
                &self.constants,
                bytemuck::cast_slice(&packet),
                t.bytes.len() / 4,
                4,
            )?;
        }
        let submission = self.submit(&batch);
        let reference = oracle()?;
        self.readback(submission, batch.output_size as u64)?;
        let mapped = self
            .staging
            .slice(..batch.output_size as u64)
            .get_mapped_range();
        let mut data = p.data.clone();
        for (table, d) in tables.iter().zip(batch.dispatches.iter().skip(1)) {
            data[table.bytes.clone()].copy_from_slice(&mapped[d.dest.clone()]);
        }
        let fragments = bytemuck::cast_slice(&mapped[batch.dispatches[0].dest.clone()]).to_vec();
        drop(mapped);
        self.staging.unmap();
        let output = (fragments, data);
        verify(&output, reference.borrow())?;
        Ok(output)
    }
}
