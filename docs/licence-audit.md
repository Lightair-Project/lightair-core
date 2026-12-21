# Licence audit

Done 20 November 2026, at lightair-core commit `9d3635f` and later, before choosing how
lightair-core is licensed to Lightair Live and Lightair Editor (proprietary App Store apps). The
question: is there anything in lightair-core that its owner, Bregas S. Wicaksono (MoonGoblin),
didn't write and so couldn't license on other terms?

**Answer: no third-party GPL code was found.** Everything in the repository is the owner's own
work, except a few permissively licensed files that carry their notices (§3).

## 1. Authorship

| Check | Result |
|---|---|
| Commit authors | One person: the owner, committing as MoonGoblin under the GitHub noreply address (239 commits on 25 November 2026; the history was rewritten that day, and three early commits that had the owner's personal address now carry the noreply one too) |
| Outside contributions (pull requests, patches, co-authors) | None |
| Files carrying someone else's copyright or licence notice | Only `crates/lightair-widgets/assets/jquery-3.7.1.min.js` (MIT, §3) |

## 2. Code that touches other projects

| What | Where | Finding |
|---|---|---|
| Effect shaders (`.effect`, 22 files + `common.inc`) | `crates/lightair-render/fx/` | Written in this project: first added in the desktop repo in `ebe8780` (12 November 2026, "lightair_fx: data-driven shader effects"), not taken from the owner's earlier OBS plugin or from OBS. Compared line by line with all 52 `.effect` files in OBS Studio's source: the only shared lines are the effect system's own API boilerplate, the technique line `vertex_shader = VSDefault(v_in);` and the two-line default vertex shader in `common.inc`. That's how a shader plugs into libobs, not creative expression; the shader bodies are original |
| WGSL ports of those effects | `crates/lightair-render/src/fx.wgsl`, `fx_prelude.wgsl` | Ports of the files above, so the same origin |
| obs-websocket v5 compatibility | `crates/lightair-remote/src/obs.rs` | An implementation of the documented protocol (message names, close codes, the auth handshake) in Lightair's own structure, mapping to Lightair's methods. No obs-websocket source is in the repository and none was copied. Reimplementing a documented protocol isn't copying its code |
| OBS scene collection import | `crates/lightair-store/src/import_obs.rs`, `studio_take_scene.rs` | Reads OBS's JSON format into Lightair's model; original translation code |
| StreamElements and Streamlabs widget compatibility | `crates/lightair-widgets/assets/se-shim.js`, `sl-shim.js` | Original scripts that recreate those platforms' widget APIs so imported widgets run; no platform code copied. Platform names are used only to say what's compatible |
| Built-in widgets (19 pages and their fields) | `crates/lightair-widgets/assets/widgets/` | Original |
| Speech to text | `crates/lightair-render/src/speech.rs` | Runs whisper.cpp (MIT) as a separate helper program; nothing linked or copied |
| OBS test fixture | `crates/lightair-store/tests/fixtures/obs-collection.json` | Made for the tests |
| Click sounds (Soft, Tick, Key, Pop) | `crates/lightair-render/src/clicks.rs` | Synthesised in code at run time from sine bodies and short noise bursts on decaying envelopes (a fixed noise seed). No recording and no third-party sample is used or bundled, so there is nothing to attribute |
| SRTLA bonding | `crates/lightair-feed/src/srtla.rs` | Written from the SRTLA protocol (how a sender registers its links with a receiver and spreads packets over them), to work with existing receivers; no receiver code is in the repository or was copied |
| RTMP, RTMPS, SRT and MPEG-TS out | `crates/lightair-feed/src/` | Written from the protocols' specifications; SRT itself comes from the `srt-tokio` crate (Apache-2.0) |
| FFmpeg in the comparison tests | `crates/lightair-feed/tests/`, `crates/lightair-render/tests/render/delivery.rs`, `crates/lightair-encode/tests/encode/software.rs`, `.github/workflows/media-oracle.yml` | FFmpeg is run as a separate program (an RTMP server, a decoder and a loudness meter to check what Lightair made) only by the tests behind each crate's `ffmpeg-oracle` feature, in CI's comparison job; plain `cargo test` never runs it; nothing linked or copied |
| Text and timer styles from the desktop's settings | `crates/lightair-overlay/src/text.rs` | Reads the settings the desktop saves for text sources (the fields and colour format of OBS's `text_ft2_source_v2` text source, which the desktop's workspaces keep) so a show draws the same everywhere; reading a file format isn't copying code |
| The camera looks (beauty, makeup, relight, grade, face shape, the tracker's smoothing) | `crates/lightair-engine/src/looks/`, `assets/effect-stack/*.json` | The owner's own Lightair Effect Stack, written for the desktop (where it was a libobs module under GPL-2.0-or-later until the desktop left libobs on 26 November 2026) and rewritten in Rust and WGSL for the live engine; licensed here by its sole author. Two libobs details are only matched for the same picture (a solid-colour pass, a sampler setting), not copied |
| Sharpen and the keyers | `crates/lightair-engine/src/keying.rs`, `src/gpu/keying.wgsl` | Compared side by side with libobs's filters on 25 November 2026: sharpen (a 4-neighbour unsharp mask), the colour key and the luma key are independent implementations of textbook maths; the chroma key's opacity and spill were rewritten from first principles that day (smoothstep opacity; spill taken out along the key colour's chroma direction with the BT.601 luma kept). Setting names, ranges and defaults follow the desktop's for compatibility |
| Streaming platforms' servers | `crates/lightair-engine/src/platforms.rs`, `src/ingest.rs` | Facts the platforms publish (ingest addresses, limits) |
| WHIP, clips and recordings | `crates/lightair-engine/src/whip.rs`, `clips.rs`, `record.rs` | Written here on the `webrtc` (MIT/Apache-2.0) and `mp4` (MIT) crates; the date conversion is a public-domain algorithm |
| Remote guests' network code (STUN binding, the network check, NAT-PMP, PCP) | `crates/lightair-guests/src/stun.rs`, `netcheck.rs`, `netwatch.rs`, `portmap.rs` | Written here from the protocols' RFCs (8489, 6886, 6887); the routing-socket calls follow the system's documented interface. |

## 3. Third-party files in the repository

| File | Licence | Obligation |
|---|---|---|
| `crates/lightair-widgets/assets/jquery-3.7.1.min.js` | MIT | Keep its header; list it in the apps' licences screen. Source and hash in `assets/SOURCE.md` |
| `crates/lightair-fonts/tests/data/Inter-Variable.ttf` | SIL OFL 1.1 (`Inter-OFL.txt` beside it) | Test data only; keep the licence with it |
| `crates/lightair-fonts/catalog/fonts-catalog.json` | Facts about Google Fonts' families (names, designers, files, hashes) from `google/fonts` | Factual data; the fonts themselves are downloaded, each with its own licence (docs/fonts.md §2) |
| `crates/lightair-isolate/src/` (the voice isolator's network and its selective-scan kernel, rewritten in Rust and Metal; added 30 November 2026) | Apache-2.0 (follows the Inworld Voice Isolator, https://github.com/inworld-ai/voice-isolator; the weights are downloaded at runtime, not in the repository) | Keep the notice in `crates/lightair-isolate/NOTICE.md` and the licence's text in `crates/lightair-isolate/LICENSE-APACHE-2.0` (the crate embeds both as `lightair_isolate::notice`). Every app that links the crate shows them with its third-party notices: the desktop in Settings › About › Licences and in the bundle's `Resources/Licences/Voice isolation.txt`; Lightair Live and Lightair Editor in theirs once their pin includes the crate. The weights are downloaded from the original's repository (its licence and notice beside them), not redistributed; Settings names their licence where it offers the download. Name the original only in notices, never as the feature's branding (Apache-2.0 §6) |
| `crates/lightair-engine/assets/effect-stack/makeup/face-{paint,liner,normal}.png`, the mesh tables in `src/looks/mesh.rs` and regions in `src/looks/face.rs` | Apache-2.0 (generated from Google MediaPipe's canonical face model) | Keep the attribution in `crates/lightair-engine/NOTICE.md` and the licence's text in `assets/effect-stack/LICENSE-APACHE-2.0`; list it in the apps' licences screen |
| The GPU encoder interfaces' declarations in `crates/lightair-encode/src/windows/nvenc.rs`, `amf.rs` and `vpl.rs` (structure layouts, constants, GUIDs, function-table and virtual-table slots, written by hand from the makers' public headers; added 5 December 2026): NVIDIA Video Codec SDK `nvEncodeAPI.h` (NVENC API 13.0, Video Codec Interface 13.0.37; Copyright (c) 2010-2024 NVIDIA Corporation), AMD Advanced Media Framework headers 1.4.36 (https://github.com/GPUOpen-LibrariesAndSDKs/AMF, tag v1.4.36, `amf/public/include`; Copyright (c) 2018 Advanced Micro Devices, Inc.), Intel oneVPL API headers 2.15 (https://github.com/intel/libvpl, tag v2.15.0, `api/vpl`; Copyright Intel Corporation) | MIT (each header's own notice) | The headers themselves are not in the repository; the transcribed declarations keep the three notices: list them with the MIT text in the desktop's licences screen. Nothing is linked: the runtimes (`nvEncodeAPI64.dll`, `amfrt64.dll`, `libmfx64-gen.dll`) come with the GPU drivers and are loaded at run time. AMD's headers add that AMD grants no codec patent licence; the patent position is the same as for the GPUs' Media Foundation encoders (the media plan's §9 in lightair-docs) |

## 4. Dependencies

345 third-party crates in the dependency tree (`cargo metadata`, all features and platforms):

| Licence | Crates |
|---|---|
| MIT and/or Apache-2.0 (in their various spellings) | 291 |
| Zlib (alone or as one choice) | 21 |
| BSD-3-Clause | 7 |
| ISC | 3 |
| Unlicense OR MIT | 3 |
| Others below | 3 |

Worth noting:

- `self_cell` (Apache-2.0 OR GPL-2.0-only) and `r-efi` (MIT OR Apache-2.0 OR LGPL-2.1-or-later):
  each offers a permissive choice, which is the one used.
- `option-ext` (MPL-2.0): file-level copyleft, compatible with proprietary apps and the App Store;
  list it, with a pointer to its source.
- `webpki-root-certs` (CDLA-Permissive-2.0): permissive; list it.
- `symphonia` 0.6 and its format and codec crates `symphonia-core`, `-common`, `-metadata`,
  `-bundle-mp3`, `-bundle-flac`, `-codec-aac`, `-codec-alac`, `-codec-pcm`, `-codec-vorbis`,
  `-format-riff`, `-format-caf` (MPL-2.0, added 5 December 2026 for `lightair-media`): file-level
  copyleft, like `option-ext`; list them, with a pointer to their source. Used for WAV, AIFF, CAF,
  MP3, FLAC and ADTS files and the MP3, FLAC, Vorbis and ALAC decoders (and AAC-LC only as the
  last resort behind the platform's decoder). Only the features needed are on
  (`default-features = false`).
- `unsafe-libopus` 0.2 (BSD-3-Clause): the Opus decoder in `lightair-media` (the encoder crate
  already used it).
- `gif` 0.13 (MIT OR Apache-2.0): animated GIF frames with their disposal methods. `image` 0.25
  (MIT OR Apache-2.0, features png, jpeg, gif, webp, bmp, tiff) reads the other stills in
  `lightair-media` (it was already in `lightair-engine` and `lightair-check`).
- `objc2-image-io` 0.3 (Zlib OR Apache-2.0 OR MIT), Apple platforms only: ImageIO, for HEIC and
  AVIF stills.
- `rubato` 5.1 with `audioadapter`, `audioadapter-buffers` and `audioadapter-sample` 5 (all MIT OR
  Apache-2.0, added 5 December 2026 for `lightair-render`'s sound): the resampler for exports,
  speech input and the Editor's player on an output at another rate (`default-features = false`:
  no FFT resampler). `hound` 3.5 (Apache-2.0): the WAV files the sound paths write.
- `lightair-media`'s reader takes `rubato` with its default FFT resampler (5 December 2026), which
  brings `realfft` 3, `rustfft` 6 and `num-complex` 0.4 (all MIT OR Apache-2.0): files' sound at
  the asked rate, synchronous and exact in length.
- `lightair-media`'s network inputs (5 December 2026): `ureq` 3 (MIT OR Apache-2.0, features
  `rustls-no-provider` and `platform-verifier`), `rustls` 0.23 with ring (Apache-2.0 OR ISC OR MIT)
  and `rustls-platform-verifier` 0.7 (MIT OR Apache-2.0): HTTP(S) range requests and HLS, with the
  same TLS setup as `lightair-live` (all three were already in the tree; no new crate). The
  Matroska, Ogg, MPEG-TS and HLS parsers are Lightair's own, written from RFC 9559, RFC 3533,
  RFC 7845, the Vorbis I specification, ISO/IEC 13818-1 and RFC 8216; no `ogg` or `m3u8-rs` crate.
- `lightair-media`'s live inputs (5 December 2026, the `net` feature): `srt-tokio` 0.4 (Apache-2.0)
  with `tokio` 1 (MIT) and `futures` 0.3 (MIT OR Apache-2.0) for SRT, `socket2` 0.5 (MIT OR
  Apache-2.0) for multicast sockets, `md-5` 0.10 and `sha2` 0.10 (both MIT OR Apache-2.0) for
  RTSP's Digest authentication; all were already in the tree. The RTMP, RTSP, SDP, RTP and RTCP
  code is Lightair's own, written from Adobe's RTMP and Enhanced RTMP specifications, RFC 2326,
  RFC 8866, RFC 3550, RFC 6184, RFC 7798, RFC 3640, RFC 7587, RFC 2250, RFC 7617 and RFC 7616.

- `lightair-encode`'s file writers (5 December 2026): `gif` 0.13 (MIT OR Apache-2.0) writes the
  GIF format and its LZW (the palettes and dithering are Lightair's own, from Wu's quantiser as
  published in Graphics Gems II and Lloyd's k-means: no crate); `png` 0.17 (MIT OR Apache-2.0) writes PNG pictures and sequences;
  `flacenc` 0.5 (Apache-2.0, `default-features = false`: no threads, no serde) encodes FLAC for
  `.flac` files and for FLAC in MP4, Matroska and WebM. WAV and RF64 are Lightair's own writer.
  Never gifski or libimagequant (AGPL and GPL).

- `lightair-vpx` and the software video codecs (5 December 2026), the media plan's phases 4 and 5:
  **libvpx** 1.15.2 (BSD-3-Clause, with the WebM Project's patent grant; C, the one C library in
  the media stack, decision D1) linked statically through `lightair-vpx`: VP8 and VP9 decoding,
  VP9 encoding (with alpha as a second stream). Found by `pkg-config`, built from the official
  release tarball (pinned by SHA-256, `LIGHTAIR_VPX_SOURCE=build`) or taken prebuilt from
  `LIGHTAIR_VPX_LIB_DIR`; the tarball's source is not in this repository. `rav1d` 1.1.0
  (BSD-2-Clause, Rust port of dav1d) decodes AV1, from its repository at the v1.1.0 commit
  `782dab2` (`cargo deny` lists the repository under `allow-git`), because the published crate
  leaves out its arm64 assembly headers. `rav1d` brings `to_method` (CC0-1.0, a public-domain
  dedication; `deny.toml` allows CC0-1.0 for it). **SVT-AV1** 3.1.2 (C, BSD-3-Clause-Clear with the
  AOMedia Patent License 1.0, the encoder only) encodes AV1 through `lightair-svtav1`, linked
  statically the same three ways as libvpx (`LIGHTAIR_SVTAV1_LIB_DIR`, `LIGHTAIR_SVTAV1_SOURCE=build`
  from the official release tarball pinned by SHA-256 and built with CMake, `pkg-config`; Windows:
  vcpkg's `svt-av1` port). It is a C library, not a Rust crate, so `deny.toml` needs no licence
  entry for it. It replaced `rav1e` (measured 0.35 dB worse at equal size and about 20 times slower;
  the media plan's decision D12), which is no longer in the tree. `zune-jpeg` 0.5 and `zune-core` 0.5 (MIT OR Apache-2.0 OR Zlib, already
  in the tree through `image`) decode Motion JPEG. Build-time only: `pkg-config` (MIT OR Apache-2.0)
  and `sha2` (MIT OR Apache-2.0) for `lightair-vpx`'s build script.

- `lightair-core/fuzz` (the fuzz targets for `lightair-media`'s demuxers, sniffing, headers and
  stills; excluded from the workspace, never shipped): `libfuzzer-sys` (MIT OR Apache-2.0, with
  LLVM's libFuzzer under Apache-2.0 WITH LLVM-exception).

No dependency is GPL-, LGPL- or AGPL-only. Each app's own `cargo deny` enforces this on its
whole tree (lightair-live docs/11 §1).

## 5. Notes

- The desktop app's Lightair Effect Stack module (GPL-2.0-or-later, same author) stays in the
  desktop repo; its looks are in lightair-core as the live engine's own Rust and WGSL (§2), which
  the author licenses here.
- Code written with AI assistance is the owner's to license, but how much of it carries copyright
  depends on the human authorship in it. This doesn't create a licensing risk for the apps; it
  only means some code may be less protectable than hand-written code.
- This is an engineering audit, not legal advice. Before a commercial launch, have a lawyer look
  at the licensing statement, the contributor terms and, if a company publishes the apps, the
  licence from the owner to that company.

## 6. Keeping it clean

- **Decision (20 November 2026): dual licence**, GPL-3.0-or-later or the copyright holder's
  commercial terms (`LICENSING.md`). Outside contributions only under the contributor licence
  agreement (`CONTRIBUTING.md`, `docs/CLA.md`), so every line stays licensable both ways.
- Before adding any file not written here, record its source and licence (as `SOURCE.md` does
  for jQuery).
- Re-run the dependency scan when dependencies change: each app's `cargo deny`, and for
  lightair-core itself, the script behind §4 (`cargo metadata` and a licence filter).
