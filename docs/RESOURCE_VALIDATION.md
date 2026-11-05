# Resource discovery and SpriteKit image validation

The reproduction is an open-source SpriteKit game, built from its unchanged
source and Xcode project. Diagnostic files live outside the repository.

Two independent compiler defects were found:

- Synchronized Xcode folders contributed sources but no resources. The target
  now discovers both through the same membership rules, respects directory
  exclusions and target-specific exceptions, resolves the parent group path,
  and keeps catalogs, bundles and explicit folder references intact. Localized
  resources retain their `.lproj` destinations. A target without an explicit
  resource phase also receives its resources.
- SpriteKit could not load the compiled catalog images. Image records used a
  fabricated `CSIX` envelope instead of native CSI records. Facet names,
  element/part tokens and the bitmap index also disagreed with CoreUI's
  contracts. `BITMAPKEYS` is keyed by the big-endian asset identifier and stores
  attribute masks, not rendition pointers or packed scale/identifier keys.
  Appearance masks must allow CoreUI's default-appearance fallback. These
  corrections make the byte API decode the catalog, but file-backed lookup
  still fails and remains an interoperability issue.

The image encoder now writes a 184-byte CSI header (`ISTC` on disk), native
slice/blend/orientation/row-byte metadata and a CELM payload (`MLEC` on disk).
PNG pixels are normalized to premultiplied BGRA and stored without compression.
This keeps the pixel representation inspectable at the cost of a larger
uncompressed catalog; IPA compression still applies. Catalog groups and
namespace folders are traversed, and missing or invalid named PNG inputs fail
the build with a diagnostic instead of disappearing silently.

The native layout was checked against Apple-shipped catalogs, and CoreUI on
the connected iPhone successfully decoded the generated image. All 17 of the game's catalog names
resolved through CoreUI's byte API, including 3x-to-2x scale fallback. This
alone does not verify UIKit's file-backed catalog lookup. Its bundled font
registered as `DFWaWaSC-W5`; AVAudioPlayer decoded and prepared its 29.06-second
music track. Audio, font and particle files were also compared byte-for-byte
with the original inputs.

To provide a working runtime path, actool also publishes default-appearance
PNGs under the catalog's logical names, with UIKit's scale and device suffixes
and namespace directories. UIKit and SpriteKit load these ordinary bundle
resources. App icons continue through their separate icon-generation path.
Appearance-specific catalog images are not exported over the default PNGs;
dynamic image appearances need the remaining catalog lookup work.

The signed compatibility build was installed and launched on the iPhone.
All 16 game image names resolved through `UIImage(named:)`, with no SpriteKit
texture-loading errors. A snapshot of the actual SpriteKit scene confirms the
ship, enemy, landscape, controls, particle flame and custom score font render.
The captured scene and the signed IPA are kept outside the repository.

Regression tests check CSI lengths, metadata, alpha premultiplication,
facet tokens, bitmap scale and appearance masks, nested catalog names, and
synchronized membership. An integration test builds an app without an explicit
resource phase and verifies media files, localized strings, a resource bundle,
font registration metadata and the compiled image catalog in the app and IPA.

This validates the resource forms exercised here. Texture-atlas compilation,
non-PNG image encoders and other CoreUI rendition types require separate
coverage; they are not established by these checks.
