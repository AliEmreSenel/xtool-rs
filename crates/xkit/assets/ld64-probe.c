/* The object the SDK builder probes a linker with: a linker that supports
 * Apple's platforms links it, and one built for ELF - as a Swift toolchain's
 * `lld` is - refuses it. Built with the Swift toolchain's clang:
 *   clang -target arm64-apple-ios13.0 -c ld64-probe.c -o ld64-probe-arm64-ios.o
 * No debug info, so the bytes are the compiler's version, not the machine's. */
int xtool_probe(void) { return 7; }
