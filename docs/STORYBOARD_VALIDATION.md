# Storyboard startup and navigation validation

SecretRoom exposed compiler defects before its application logic ran. The
original device exception was `NSInternalInconsistencyException: The value data
is invalid`, raised by `UINib instantiateWithOwner:options:`. The generated
Info.plist also expanded the scene delegate class to `.SceneDelegate`.

The compiler now writes the actual NIBArchive layout: four counted tables for
objects, keys, typed values and classes. Object entries identify a class and a
range of values; value entries carry a key index and an explicit type tag.
Strings are NSString objects referenced from the graph. Varints use the low
seven bits first, with bit 7 marking the final byte. This replaces the former
string-pool/record-terminator model, which could round-trip through its own
reader but was rejected by UIKit.

The runtime property names and types were checked against nibs Xcode
compiles. Apple's ibtool manual also
specifies that `--module` supplies the module for classes with
`customModuleProvider="target"`.

Relevant contracts include:

- UIKit attributes use runtime keys and scalar types, rather than XML
  attribute names and string values. Arrays use `NSInlinedValue` and repeated
  `UINibEncoderEmptyKey` references. Boolean tags are 4 for false and 5 for true,
  as in Apple's archived collection objects.
- Custom classes use UIClassSwapper, a module-qualified UIClassName and the
  original UIKit class. Build settings derive PRODUCT_MODULE_NAME from the
  product name and honor Xcode's identifier modifiers.
- Connections carry UILabel, UISource and UIDestination. Event connections
  also carry UIEventMask. Storyboard placeholders receive sceneViewController;
  segue templates receive their source through a viewController outlet.
- Button configuration titles use attributed strings. A plain NSString here
  caused `_UIButtonUpdateStringAttributes` to send an attributed-string
  selector to NSString and abort.
- Layout constraints use NSConstantV2 for double constants and integer
  priorities. Safe-area guides include the four named system constraints that
  UIKit updates as safe-area insets change. A guide with only an identifier
  remained unconstrained: the device reported a 284-by-0 guide in a 390-by-844
  root view, with ambiguous content positions.

Regression coverage checks independent wire bytes, malformed input, module
expansion, typed view graphs, outlet/action references, segue source wiring,
button title types, and safe-area system constraints. Device validation uses
the original SecretRoom sources, real signing and installation, an exception
breakpoint, and inspection of the live view hierarchy. Diagnostic files are
kept outside the repository.

The live safe-area fix was verified at `{0,47,390,763}` on the iPhone's
390-by-844 view, with the puzzle stack at `{24,71,342,410.667}`. Correct-code
navigation and the Close unwind were exercised through the real button event
connections; the wrong code displayed its expected error message.

Color validation also exposed a missing UIButtonConfigurationBackground.
A filled style with a nil background rendered only the title. The default
background and customization flags were captured from UIKit's actual
`filledButtonConfiguration` using NSKeyedArchiver on the device. Those defaults
allow UIKit to resolve its fill from the tint, control state and traits;
explicit base foreground/background colors remain configuration overrides.
System-font traits were checked against an archived native bold system font.

Both the puzzle and secret scenes were captured and visually checked in light
and dark appearances on the iPhone 13. Unlock and Close have blue filled
backgrounds and white titles; primary text, secondary labels and scene
backgrounds adapt to the appearance. Both scenes fit the safe area, and Close
returns to the puzzle after correct-code navigation. This verifies the colors
and controls used by SecretRoom, rather than every UIKit color/style option.
