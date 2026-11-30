# lightair-isolate: notices

## Inworld Voice Isolator (Apache-2.0)

This crate runs the Inworld Voice Isolator's network (https://github.com/inworld-ai/voice-isolator):
the band-split dual-path architecture, its streaming and offline rendering, and its selective-scan
Metal kernel are followed here, rewritten in Rust and Metal for Lightair's own kernels. The
model's weights aren't part of this repository: the app downloads them (`src/files.rs`) when the
person asks.

The original's notice:

> Inworld Voice Isolator
> Copyright 2026 Inworld AI
>
> The model weights were trained on Inworld's first-party data, including data purchased from
> vendors under private terms, and on these third-party datasets:
>
> - VocalSet — CC BY 4.0, https://zenodo.org/records/1442513
> - IndicVoices-R — CC BY 4.0, https://huggingface.co/datasets/ai4bharat/indicvoices_r
> - VCTK — ODC-By 1.0, https://datashare.ed.ac.uk/handle/10283/2119

Licensed under the Apache License, Version 2.0; the licence's text is in `LICENSE-APACHE-2.0`.
Changed: the network rewritten as Metal kernels and Rust (packed band layers, a ring attention
cache with 8-bit keys and values, fused multiply epilogues), the PyTorch code not used.

The rest of this crate is Lightair's own code, under the repository's licence.
