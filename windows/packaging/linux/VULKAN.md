# Hlas for Linux - experimental Vulkan build

For x64 Ubuntu 22.04+ and Debian 12+. Local inference needs AVX2, FMA and F16C.
This is a separate build, not a second Debian package. It shares the settings,
keys and models of the CPU version; quit that version before starting this one.

Install the system Vulkan loader (`libvulkan1`) and a Vulkan-capable GPU driver
(Mesa's `mesa-vulkan-drivers` for supported AMD/Intel hardware, or your NVIDIA
driver). ALSA (`libasound2` on 22.04/Debian 12, `libasound2t64` on 24.04+),
`libstdc++6` and `libgcc-s1` are also required. Do not copy the SDK
from the build machine or replace the system glibc.

Extract `Hlas-linux-x64-vulkan.tar.gz` into a directory you own, then run:

```bash
cd hlas-linux-x64-vulkan
./hlas --download-model
./hlas
```

Set a desktop keyboard shortcut to the absolute path followed by `--toggle`,
for example `/home/you/Applications/hlas-linux-x64-vulkan/hlas --toggle`. GNOME needs the
AppIndicator extension for the tray. On the first Wayland portal dialog, enable
**Remember This Selection**. Run `./hlas --set-key groq` (or `openai` or
`hlascloud`), paste the key on stdin, then press Enter and Ctrl+D.

The Vulkan build is experimental. Driver support and GPU performance vary;
use the CPU .deb or AppImage if it cannot start or transcribe reliably.
