# MLX runtime packaging inputs

`cidx runtime package` takes the MLX, mlx-c, metal-cpp, fmt and nlohmann/json licenses from the Ollama app that supplies the runtime. MLX compiles in more third-party code whose notices Ollama does not ship, so these files carry them. The first five are the notices in the MLX source at `fc344c986c4169d99f76b5d95ae6b4a58a359a63`, the commit the pinned runtime was built from, with comment markers removed. The rest come from the upstream projects that the MLX source cites, as the table says.

| File | Source | What MLX compiles in | Compiled into |
| --- | --- | --- | --- |
| `LICENSE-pocketfft` | MLX `mlx/3rdparty/pocketfft.h` (BSD-3-Clause) | the CPU FFT | `libmlx.dylib` |
| `LICENSE-small_vector` | MLX `mlx/small_vector.h` (V8, BSD-3-Clause) | the small vector | `libmlx.dylib` |
| `LICENSE-threadpool` | MLX `mlx/threadpool.h` (zlib) | the thread pool, also copied into the jaccl backend | `libmlx.dylib` |
| `LICENSE-expm1f` | MLX `mlx/backend/metal/kernels/expm1f.h` (BSD-2-Clause) | `expm1f` | `mlx.metallib`, and the kernel source `libmlx.dylib` embeds |
| `LICENSE-cexpf` | MLX `mlx/backend/metal/kernels/cexpf.h` (Apache-2.0, from NVIDIA Thrust), followed by the Apache License 2.0 text | `cexpf` | `mlx.metallib`, and the kernel source `libmlx.dylib` embeds |
| `LICENSE-pytorch` | PyTorch `LICENSE` at `a82aae9d4a7827849ce50f31c4c7ee8f278d05f5`, which `kernels/utils.h` cites and which matches PyTorch's current `LICENSE` (BSD-3-Clause) | `fp8.h`'s Float8 conversion, `hypot` from `c10/metal/utils.h`, and the CPU `erf` in `backend/cpu/simd/math.h` | `mlx.metallib`, and `libmlx.dylib` |
| `LICENSE-fastermath` | the header of `src/exp.c` in akohlmey/fastermath, which has no license file (BSD-3-Clause) | the Cephes-derived `exp` polynomial in `backend/cpu/simd/math.h` | `libmlx.dylib` |
| `LICENSE-simd_utils` | JishinMaster/simd_utils `LICENSE` at `3c1433a86fb38edcc9b02039f3c9a65b16640976` (BSD-2-Clause) | the Cephes-derived `sincos` in `backend/cpu/simd/math.h` | `libmlx.dylib` |
| `LICENSE-neon_mathfun` | the header of `neon_mathfun.h` at that simd_utils commit, by Julien Pommier (zlib) | the same `sincos`, which simd_utils took from it | `libmlx.dylib` |
| `LICENSE-fp16` | Maratyszcza/FP16 `LICENSE` (MIT) | the float16 conversions in `mlx/types/fp16.h` | `libmlx.dylib` |
| `LICENSE-numpy` | NumPy `LICENSE.txt` at `1d49c7f7ff527c696fc26ab2278ad51632a66660`, the commit `mlx/einsum.cpp` cites (BSD-3-Clause) | the einsum path search | `libmlx.dylib` |
| `LICENSE-opt_einsum` | dgasmith/opt_einsum `LICENSE` (MIT) | the same search, which NumPy's comes from | `libmlx.dylib` |
| `LICENSE-supervised-lda` | angeloskath/supervised-lda `LICENSE` (MIT) | the `.npy` reader `mlx/io/load.cpp` adapts | `libmlx.dylib` |

Pass them when packaging:

```sh
for f in packaging/mlx-runtime/LICENSE-*; do set -- "$@" --file "$(basename "$f")=$f"; done
cidx runtime package "$@" --out "$OUT"
```

The audit also found references that cite an algorithm or a document rather than copied code, which need no notice: VkFFT and Eric Bainville's page for the Metal FFT, CUB's merge sort for the Metal sort, JAX's PRNG design and the Random123 paper for Threefry, a TensorFlow gradient formula, and an OpenCV CMake file. MLX's Metal `erf` follows a Stack Overflow answer by Norbert Juffa, which `NOTICE.md` credits. mlx-c at `a26f2d584a14ec619ae8db9a09be03becd47598a` cites no third-party code. The runtime does not compile in gguflib: the binary reports that GGUF needs `MLX_BUILD_GGUF=ON`. Re-audit the MLX and mlx-c sources and run `strings` on all three files when the pinned runtime changes.
