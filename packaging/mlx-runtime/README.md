# MLX runtime packaging inputs

`cidx runtime package` takes the MLX, mlx-c, metal-cpp, fmt and nlohmann/json licenses from the Ollama app that supplies the runtime. MLX and those libraries compile in more third-party code whose notices Ollama does not ship, so these files carry them. The first five are the notices in the MLX source at `fc344c986c4169d99f76b5d95ae6b4a58a359a63`, the commit the pinned runtime was built from, with comment markers removed. The rest come from the upstream projects that the MLX or library source cites, as the table says.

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
| `LICENSE-json-third-party` | the License section of nlohmann/json's `README.md` at `v3.11.3`, which MLX's `CMakeLists.txt` fetches, and the MIT text from that tag's `LICENSES/MIT.txt` with the copyright lines of the `SPDX-FileCopyrightText` headers in `serializer.hpp` and `to_chars.hpp` | Björn Hoehrmann's UTF-8 decoder (`serializer::decode`) and Florian Loitsch's Grisu2 (`dtoa_impl::grisu2`), which `nm` shows in the binary | `libmlx.dylib` |

Pass them when packaging:

```sh
for f in packaging/mlx-runtime/LICENSE-*; do set -- "$@" --file "$(basename "$f")=$f"; done
cidx runtime package "$@" --out "$OUT"
```

The audit also found references that cite an algorithm or a document rather than copied code, which need no notice: VkFFT and Eric Bainville's page for the Metal FFT, CUB's merge sort for the Metal sort, JAX's PRNG design and the Random123 paper for Threefry, a TensorFlow gradient formula, and an OpenCV CMake file. MLX's Metal `erf` follows a Stack Overflow answer by Norbert Juffa, which `NOTICE.md` credits. mlx-c at `a26f2d584a14ec619ae8db9a09be03becd47598a` cites no third-party code. The runtime does not compile in gguflib: the binary reports that GGUF needs `MLX_BUILD_GGUF=ON`. Re-audit the MLX and mlx-c sources and run `strings` on all three files when the pinned runtime changes.

The Hadamard transform's tables in MLX's `backend/common/hadamard.h` are the literal ±1 matrices of orders 12, 20 and 28, copied from Neil Sloane's library at <http://neilsloane.com/hadamard/>, which states no license, and `libmlx.dylib` embeds them. They need no notice, because a Hadamard matrix of a given order is a mathematical object with no expressive choice in it.

### Bundled libraries

MLX fetches its libraries in its `CMakeLists.txt`. On macOS the pinned runtime compiles in three of them and takes BLAS, LAPACK, Metal, Foundation and QuartzCore from the system. `nm -C` on both slices of `libmlx.dylib` shows which, and `libmlxc.dylib` holds none of them. Each library's own sources were searched for embedded third-party code at the version MLX pins:

- nlohmann/json `v3.11.3`. Ollama ships Niels Lohmann's license. Its README credits Björn Hoehrmann's UTF-8 decoder and Florian Loitsch's Grisu2, both compiled in, so `LICENSE-json-third-party` carries them. It also contains Hedley, which is CC0-1.0 and asks for no notice, and Abseil's `integer_sequence` (Apache-2.0), which `cpp_future.hpp` compiles only before C++14. MLX builds as C++20, so json uses `std::index_sequence` instead. The jaccl backend fetches the same release.
- fmt `12.1.0`, header-only. Its `LICENSE` matches the one Ollama ships. Its Dragonbox float formatting is compiled in, and fmt's source credits it only with a link to jk-jeon/dragonbox, under fmt's own license. MLX includes only `fmt/format.h`, so Paul Dreik's `safe_duration_cast` and Pavel Novikov's digit writer in `chrono.h` are not compiled in. fmt's license also waives the notice for portions embedded in object code.
- metal-cpp from `metal-cpp_26.zip`. Every header is Apple's under Apache-2.0, its `LICENSE.txt` is byte-identical to the one Ollama ships, and it has no `NOTICE` file.
- pocketfft, vendored as `mlx/3rdparty/pocketfft.h`. `LICENSE-pocketfft` already names Matteo Frigo and the Massachusetts Institute of Technology for its DCT-IV code.

The rest are not built into this runtime: OpenBLAS and dlfcn-win32 are Windows-only, CCCL, NVTX, the cuDNN frontend and CUTLASS belong to the CUDA backend, nanobind to the Python bindings, doctest to the tests, and gguf-tools to `MLX_BUILD_GGUF`.

## Changing the pinned runtime

`PINNED_RUNTIME` in `src/runtime.rs` holds every fact about the runtime cidx loads: the package version, the three SHA-256 digests, what `mlx_version` reports, the MLX and mlx-c commits and the Ollama release it came from. The loader's digests, the version `cidx runtime fetch` installs and the provenance in `NOTICE.md` all read it. A published runtime version is immutable, so a different runtime always gets a new version.

1. Take the new runtime directory, such as a newer Ollama's `mlx_metal_v3`, and read its MLX and mlx-c commits from that Ollama release's `MLX_VERSION` and `MLX_C_VERSION`. gemlet fixes the Ollama directory it searches (`OLLAMA_RUNTIME`, `mlx_metal_v3`) and the MLX minor release it accepts (`SUPPORTED_MLX`, 0.32) in `src/mlx_runtime.rs`, and takes neither from cidx. A runtime from another directory or MLX minor release needs a gemlet change, with new bindings when the mlx-c API changed, and a cidx that pins that gemlet commit. `gemlet_searches_and_accepts_the_pinned_runtime` fails until they agree.
2. Re-audit the notices at those commits as described above, and update the files here and `NOTICES` in `src/runtime.rs` to match.
3. Run gemlet's QQI golden test and cidx's light and full retrieval evals on the new runtime through `CIDX_MLX_DIR`, which loads a runtime without checking digests.
4. In `PINNED_RUNTIME`, set a new `version`, `mlx-c-<release>-<revision>` with the revision bumped for the same mlx-c release, the digests, `mlx_version` and the provenance fields. Add the same version and digests as a new row of `RELEASED_RUNTIMES` in the `runtime` tests and leave every earlier row unchanged. The test fails when the pinned digests differ from the row for the pinned version, so changing the digests without a new version fails. A revision that changes only the notices, such as one that adds a license file, keeps the digests under a new version.
5. Build the package with `cidx runtime package` and publish it with `scripts/publish-runtime.sh`, which fetches it back with the new cidx, before releasing a cidx that loads it.
