# Graphics and desktop cache sources

## Windows

`Local` and `LocalLow` refer to the current user's Windows known folders. The catalog uses the exact cache locations below. [Microsoft Known Folder IDs](https://learn.microsoft.com/en-us/windows/win32/shell/knownfolderid)

| Cache | Location | Evidence |
| --- | --- | --- |
| DirectX | `Local/D3DSCache` | The runtime uses this cache for shader compilation and integrates it with Disk Cleanup. AMD's cold-start testing procedure confirms the path. [DirectX shader cache specification](https://microsoft.github.io/DirectX-Specs/d3d/ShaderCache.html), [AMD GPUOpen, slide 35](https://gpuopen.com/download/GDC-2023-AMD-Ryzen-Processor-Software-Optimization.pdf#page=35) |
| NVIDIA | `Local/NVIDIA/DXCache`, `Local/NVIDIA/GLCache`, `Local/NVIDIA Corporation/NV_Cache` | NVIDIA identifies these directories for removing cache contents and says applications rebuild them when next launched. The support procedure disables the cache and reboots before clearing it to avoid active use. [NVIDIA support](https://nvidia.custhelp.com/app/answers/detail/a_id/5735) |
| NVIDIA, LocalLow | `LocalLow/NVIDIA/DXCache`, `LocalLow/NVIDIA/PerDriverVersion/DXCache` | Gaijin's support procedure identifies the first path. A developer reports observing the second exact path for DirectX 12. [Gaijin support](https://support.gaijin.net/hc/en-us/articles/30268449678994-How-to-clear-NVIDIA-and-DirectX-cache), [NVIDIA developer forum report](https://forums.developer.nvidia.com/t/dxcache-issues-file-path/283472) |
| AMD | `Local/AMD/DxCache`, `Local/AMD/DxcCache`, `Local/AMD/DX9Cache`, `Local/AMD/GLCache`, `Local/AMD/VkCache` | AMD documents the Adrenalin reset and lists `DxCache`, `GLCache` and `VkCache` for testing with a cold cache. Unity lists the additional `DxcCache` and `DX9Cache` paths. [AMD Adrenalin support](https://www.amd.com/en/resources/support-articles/faqs/DH3-012.html), [AMD GPUOpen, slide 35](https://gpuopen.com/download/GDC-2023-AMD-Ryzen-Processor-Software-Optimization.pdf#page=35), [Unity GPU troubleshooting](https://docs.unity.com/en-us/engine/6000.7/manual/platform-specific/windows/develop/troubleshoot-gpu-crash) |
| Intel | `Local/Intel/ShaderCache`, `LocalLow/Intel/ShaderCache` | Unity identifies the Local path and documents clearing it. Intel developer support reproduced generation of files in the LocalLow cache. Intel's precompiled shader service separately distributes cloud data. [Unity GPU troubleshooting](https://docs.unity.com/en-us/engine/6000.7/manual/platform-specific/windows/develop/troubleshoot-gpu-crash), [Intel developer support](https://community.intel.com/t/shadercache-shadercachefilebackedemptycachefileexception-after-driver-update/122613/6), [Intel Precompiled Shaders](https://www.intel.com/content/www/us/en/support/articles/000102440/graphics.html) |
| Explorer thumbnails | `Local/Microsoft/Windows/Explorer/thumbcache_*.db` | Explorer generates a shared thumbnail cache. Microsoft support documents this immediate-file pattern. The rest of the Explorer directory and `Thumbs.db` in user folders are outside the catalog. [Microsoft thumbnail cache API](https://learn.microsoft.com/en-us/windows/win32/api/thumbcache/nn-thumbcache-ithumbnailcache), [Microsoft Community support](https://learn.microsoft.com/en-us/answers/questions/3238951/windows-10-thumbnail-previews) |

## Linux

`$XDG_CACHE_HOME` defaults to `$HOME/.cache`. [XDG Base Directory Specification](https://specifications.freedesktop.org/basedir/latest/)

| Cache | Location | Evidence |
| --- | --- | --- |
| Mesa | `$XDG_CACHE_HOME/mesa_shader_cache`, `$XDG_CACHE_HOME/mesa_shader_cache_db` | Mesa documents these directories for its multi-file and Mesa-DB implementations. The Fossilize `mesa_shader_cache_sf` directory can also contain externally provisioned read-only shader databases, so the catalog excludes it. [Mesa environment variables](https://docs.mesa3d.org/envvars.html#envvar-MESA_SHADER_CACHE_DIR) |
| NVIDIA | `$XDG_CACHE_HOME/nvidia/GLCache`, `$XDG_CACHE_HOME/.nv/GLCache`, `$HOME/.nv/GLCache` | NVIDIA specifies the current and legacy locations and explicitly describes removing the legacy `GLCache` and regenerating it in the current location. [NVIDIA Linux driver documentation](https://download.nvidia.com/XFree86/Linux-x86_64/570.124.04/README/openglenvvariables.html) |
| Desktop thumbnails | `$XDG_CACHE_HOME/thumbnails/{normal,large,x-large,xx-large}` | Freedesktop defines four thumbnail size directories with 32-digit hexadecimal PNG filenames. Shared thumbnail repositories and failure markers sit outside these targets. [Thumbnail directory](https://specifications.freedesktop.org/thumbnail/latest/directory.html), [Thumbnail filenames](https://specifications.freedesktop.org/thumbnail/latest/thumbsave.html), [Thumbnail deletion](https://specifications.freedesktop.org/thumbnail/latest/delete.html) |

## macOS

The graphics and shell catalog has no macOS filesystem targets. Apple describes the system Metal shader cache and separately describes the Quick Look reset tool, without documenting stable cache paths for filesystem cleanup. [Apple Metal shader cache](https://developer.apple.com/videos/play/wwdc2020/10615/?time=342), [Apple Quick Look diagnostics](https://developer.apple.com/library/archive/documentation/UserExperience/Conceptual/Quicklook_Programming_Guide/Articles/QLDebugTest.html)

## Regeneration and exclusions

Local shader caches rebuild from installed software as it runs. The first launch or encounter with a shader can take longer or stutter. Precompiled shader delivery, game-managed shader downloads and archives, game installations, driver installers, driver settings, and system-wide cache folders fall outside these rules. Linux app-specific cache-path overrides such as `MESA_SHADER_CACHE_DIR` and `__GL_SHADER_DISK_CACHE_PATH` are outside the catalog. [Microsoft Advanced Shader Delivery](https://devblogs.microsoft.com/directx/introducing-advanced-shader-delivery/), [Intel Precompiled Shaders](https://www.intel.com/content/www/us/en/support/articles/000102440/graphics.html)

Thumbnail regeneration needs access to the underlying file. Previews for removable, network, or cloud-only files can stay unavailable until their source is reachable again. Thumbnail creation can use CPU and disk when folders are next opened. [Freedesktop thumbnail creation](https://specifications.freedesktop.org/thumbnail/latest/creation.html), [Microsoft thumbnail cache API](https://learn.microsoft.com/en-us/windows/win32/api/thumbcache/nn-thumbcache-ithumbnailcache)
