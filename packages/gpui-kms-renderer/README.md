# gpui-kms-renderer

This is a modified build of [gpui_renderer_wgpu 0.3.0](https://crates.io/crates/gpui_renderer_wgpu/0.3.0)
for [gpui-kms](https://github.com/ignito-dev/gpui-kms). Applications
using the Linux display backend can depend on `gpui-kms` directly.

The added `WgpuRenderer::new_with_surface` constructor accepts an existing
wgpu surface, including a Vulkan direct display surface. Pass the same
wgpu instance that created the surface. The Rust library name remains
`gpui_renderer_wgpu`.

The renderer is licensed under Apache-2.0. See the
[attribution and changes](https://github.com/ignito-dev/gpui-kms/blob/v0.1.0-experimental/NOTICE)
for upstream provenance.
