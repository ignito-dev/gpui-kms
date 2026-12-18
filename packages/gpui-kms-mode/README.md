# gpui-kms-mode

Select a display mode shared by DRM and Vulkan. This crate provides the
mode selection logic used by [gpui-kms](https://github.com/ignito-dev/gpui-kms)
and its hardware probe. It does not open devices.

Pass the DRM candidates and Vulkan timings to `select_mode`. Use
`ModeChoice::Auto` to prefer the current mode, then a preferred mode,
then the largest shared mode. Use `ModeChoice::Exact` to require a
resolution and a refresh rate in millihertz. A match contains indices
into the original inventories.
