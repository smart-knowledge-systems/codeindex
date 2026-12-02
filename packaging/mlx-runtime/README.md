# MLX runtime packaging inputs

`cidx runtime package` takes the MLX, mlx-c, metal-cpp, fmt and nlohmann/json licenses from the Ollama app that supplies the runtime. MLX compiles in more third-party code whose notices Ollama does not ship, so these files carry them. Each is the notice from the MLX source at `fc344c986c4169d99f76b5d95ae6b4a58a359a63`, the commit the pinned runtime was built from, with comment markers removed.

| File | Source in MLX | Compiled into |
| --- | --- | --- |
| `LICENSE-pocketfft` | `mlx/3rdparty/pocketfft.h` (BSD-3-Clause) | `libmlx.dylib`, the CPU FFT |
| `LICENSE-small_vector` | `mlx/small_vector.h` (V8, BSD-3-Clause) | `libmlx.dylib` |
| `LICENSE-threadpool` | `mlx/threadpool.h` (zlib) | `libmlx.dylib` |
| `LICENSE-expm1f` | `mlx/backend/metal/kernels/expm1f.h` (BSD-2-Clause) | `mlx.metallib` |
| `LICENSE-cexpf` | `mlx/backend/metal/kernels/cexpf.h` (Apache-2.0, from NVIDIA Thrust), followed by the Apache License 2.0 text | `mlx.metallib` |

Pass them when packaging:

```sh
for f in packaging/mlx-runtime/LICENSE-*; do set -- "$@" --file "$(basename "$f")=$f"; done
cidx runtime package "$@" --out "$OUT"
```

The runtime does not compile in gguflib: the binary reports that GGUF needs `MLX_BUILD_GGUF=ON`. Re-audit with `strings` and `nm` on all three files when the pinned runtime changes.
