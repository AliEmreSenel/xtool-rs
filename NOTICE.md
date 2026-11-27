# Notices

xtool-rs
Copyright (C) 2026 Ali Emre Senel

This program is free software: you can redistribute it and/or modify it
under the terms of the GNU General Public License as published by the Free
Software Foundation, either version 3 of the License, or (at your option) any
later version.

This program is distributed in the hope that it will be useful, but WITHOUT
ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS
FOR A PARTICULAR PURPOSE. See the GNU General Public License for more details.

You should have received a copy of the GNU General Public License along with
this program in [LICENSE](LICENSE). If not, see <https://www.gnu.org/licenses/>.

## xtool

This project is a Rust port of [xtool](https://github.com/xtool-org/xtool),
and portions of it are derived from that project, which is distributed under
the following license:

```text
MIT License

Copyright (c) 2024 Kabir Oberai

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

This project is not affiliated with or endorsed by the xtool project or its
authors.

## OpenAppleMacros

xtool's expansions of SwiftUI's `@State`, `@Entry` and `@Animatable` macros
and their helper macros, and of FoundationModels' `@Generable`, `@Guide` and
`@SessionPropertyEntry` (`crates/xkit/src/macros/swiftui.rs`,
`crates/xkit/src/macros/animatable.rs` and
`crates/xkit/src/macros/foundationmodels.rs`) are derived from
[OpenAppleMacros](https://github.com/xtool-org/OpenAppleMacros), which is
distributed under the following license:

```text
MIT License

Copyright (c) 2025 Kabir Oberai

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

The AppIntents macros (`crates/xkit/src/macros/appintents.rs`) are xtool's
own, written from the contract the SDK's interface declares. No Apple macro
implementation is included in or distributed with this project.

## sweetpad

xtool's App Intents metadata extraction and App Shortcuts phrase models
(`crates/xkit/src/appintents/`) are derived from
[sweetpad](https://github.com/sweetpad-dev/sweetpad). The English negative
phrases (`crates/xkit/src/appintents/negatives.json`) and the test fixtures
(`crates/xkit/tests/fixtures/appintents/`) are sweetpad's captures of
Xcode's output for sweetpad's own probe sources. sweetpad is
distributed under the following license:

```text
Copyright (c) 2024 Yevenii Hyzyla

Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated
documentation files (the "Software"), to deal in the Software without restriction, including without limitation the
rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit
persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or substantial portions of the
Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE
WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR
COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
```

## rules_applecross

xtool's compilation of Icon Composer icons into an asset catalog
(`crates/xkit/src/actool/layered.rs`) is derived from the clean-room actool of
[rules_applecross](https://github.com/apple-cross-toolchain/rules_applecross)
and its documentation of the catalog format Xcode writes. rules_applecross is
distributed under the Apache License, Version 2.0, whose text is in
[LICENSES/Apache-2.0.txt](LICENSES/Apache-2.0.txt).

The derived code was changed: it was ported to xtool's own catalog writer,
and inputs the original refuses as not established are read leniently instead
(unknown keys are ignored, and values too close to Xcode's thresholds to
decide are taken as computed), so that a project's icon still builds.

## Apple's ld64

`xtool sdk ld64` downloads Apple's ld64 linker, as packaged by the
[cctools-port](https://github.com/tpoechtrager/cctools-port) project, at one
pinned commit, and builds it on the user's machine. ld64 is Apple's software
under the Apple Public Source License 2.0, which is not compatible with the
GPL. No part of it is included in or distributed with this project. The build
installs Apple's license beside the binary it produces.

## Trademarks

Apple, Xcode, iPhone, iPad, iOS, macOS, Metal, Swift and other Apple names
are trademarks of Apple Inc., registered in the U.S. and other countries and
regions. They are used here only to describe what this software interoperates
with. This project is not affiliated with, sponsored by or endorsed by Apple
Inc.
