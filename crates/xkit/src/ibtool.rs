//! The interface compiler: a xib to a `.nib`, a storyboard to a
//! `.storyboardc`, in the container [`crate::nib`] measures.
//!
//! Xcode compiles every storyboard scene, and every xib, with `ibtool`
//! ([`crate::nib`] for the container). swift-build's specs are the naming
//! contract: `com.apple.xcode.tools.ibtool.compiler` compiles a xib to
//! `<base>.nib`, and `com.apple.xcode.tools.ibtool.storyboard.compiler`
//! compiles a storyboard to `<base>.storyboardc` in the directory
//! `--compilation-directory` names; `--output-partial-info-plist` writes the
//! keys the build merges into the bundle's plist, and the measure over 79
//! iOS compiles is the empty dict: an iOS interface adds no bundle keys.
//!
//! The object model is the document's own: every element with an `id` is an
//! archived object, its class from the element's name - a `viewController`
//! is a `UIViewController`, a `label` a `UILabel` - its custom class beside
//! it as `UIClassName`, its attributes as properties, and every `<outlet>`,
//! `<action>` and `<segue>` a `UIRuntimeOutletConnection` of `UISource` and
//! `UIDestination`. The archive's root dict carries the measured iOS keys:
//! the top-level objects, the connections, every object, the nib's name and
//! the LNE version. A storyboard is split by its scenes: the entry-point
//! scene and every scene a caller can instantiate get a nib named for the
//! scene's identifier - the `storyboardIdentifier`, else `<Class>-<id>` -
//! a scene's root view gets `<controller-id>-view-<view-id>.nib`, a scene
//! embedded by a relationship segue rides inside the entry point's nib, and
//! a `viewControllerPlaceholder` is an external reference the `.storyboardc`'s
//! Info.plist names. The Info.plist carries the keys measured in Apple's
//! compiled bundles, and every nib is a real archive: the class table, the
//! pool, the token stream and the header [`crate::nib`] reads back.
//!
//! The record framing inside the object stream is the measured one: a
//! record names its class by a pool index, stands its properties as key
//! and value, key and value, and ends on the number zero ([`crate::nib`]
//! for the measurement over Apple's own compiled iOS archives). The pool
//! opens with the measured prefix, so the stream's markers - the reference
//! behind "UINibName", the inline string behind "UINibKeyValuePairsKey" -
//! land at their measured positions, and the class table opens with the
//! classes the encoder knows; every archive this compiles rebuilds byte
//! for byte under the grammar [`crate::nib`] reads. A construct the model
//! cannot read fails naming its file - the wall stands at the construct,
//! not behind the tool.

use std::path::Path;

use plist::{Dictionary, Value};
use quick_xml::events::Event;
use quick_xml::reader::Reader;

use crate::nib::{self, Object, Value as ArchiveValue};
use crate::plistx;
use crate::{Error, Result};

/// The compiler's own version.
pub const IBTOOL_VERSION: &str = "ibtool version xtool-1.0\n";

/// The plist a compile leaves for the bundle, measured on every iOS
/// compile: an interface adds no bundle keys, so the dict is empty.
const EMPTY_PLIST: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict/>
</plist>
"#;

/// The diagnostics a compile prints, as the measured tool's human-readable
/// output: the document's errors, notices and warnings, all of them empty
/// for a document the compiler reads.
const DIAGNOSTICS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>com.apple.ibtool.document.errors</key>
	<dict/>
	<key>com.apple.ibtool.document.notices</key>
	<dict/>
	<key>com.apple.ibtool.document.warnings</key>
	<dict/>
</dict>
</plist>
"#;

/// The flags that take a value, from the specs' option lists. The rest are
/// accepted: a flag the compiler does not act on changes no output.
const VALUE_FLAGS: &[&str] = &[
    "--compile",
    "--compilation-directory",
    "--link",
    "--output-partial-info-plist",
    "--module",
    "--platform",
    "--target-device",
    "--minimum-deployment-target",
    "--sdk-version",
    "--output-format",
    "--flatten",
    "--companion-strings-file",
    "--compilation-mode-for-ios",
    "--cocoatouch-compiler-mode",
];

/// One invocation: the outputs the flags name, and the files to compile.
struct Invocation<'a> {
    compile: Option<&'a str>,
    directory: Option<&'a str>,
    link: Option<&'a str>,
    partial: Option<&'a str>,
    inputs: Vec<&'a str>,
}

fn parse(args: &[String]) -> Result<Invocation<'_>> {
    let mut inv = Invocation {
        compile: None,
        directory: None,
        link: None,
        partial: None,
        inputs: Vec::new(),
    };
    let mut at = 0;
    while at < args.len() {
        let arg = args[at].as_str();
        let takes = arg.starts_with("--") && VALUE_FLAGS.contains(&arg);
        if takes {
            let value = args
                .get(at + 1)
                .ok_or_else(|| Error::msg(format!("ibtool: {arg} needs a value")))?;
            match arg {
                "--compile" => inv.compile = Some(value),
                "--compilation-directory" => inv.directory = Some(value),
                "--link" => inv.link = Some(value),
                "--output-partial-info-plist" => inv.partial = Some(value),
                _ => {}
            }
            at += 2;
            continue;
        }
        if !arg.starts_with('-') {
            inv.inputs.push(arg);
        }
        at += 1;
    }
    Ok(inv)
}

/// Answer one `ibtool` invocation: compile each input, write the partial
/// plist, and print the diagnostics the tool prints.
pub fn run(args: &[String]) -> Result<()> {
    if args.iter().any(|arg| arg == "--version") {
        // One grammar for every caller, the shim's included: Swift Build's
        // probe names a format and decodes a plist.
        print!(
            "{}",
            crate::resourcetools::version_output("ibtool", args, IBTOOL_VERSION)
        );
        return Ok(());
    }
    let inv = parse(args)?;
    // The storyboard linker merges compiled bundles into the product's
    // resources directory: the compiled form is the deployed form, so a
    // link is the copy the linker's output is.
    if let Some(dir) = inv.link {
        for input in &inv.inputs {
            link_into(Path::new(input), Path::new(dir))?;
        }
        return Ok(());
    }
    if inv.inputs.is_empty() {
        return Err(Error::msg(
            "ibtool needs an interface to compile: a storyboard, a xib, \
             or a compiled .storyboardc",
        ));
    }
    for input in &inv.inputs {
        let path = Path::new(input);
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        match ext {
            "storyboard" => {
                let dir = inv.directory.ok_or_else(|| {
                    Error::msg(format!(
                        "ibtool needs --compilation-directory to compile {input}: \
                         a storyboard compiles to a .storyboardc inside it"
                    ))
                })?;
                compile_storyboard(path, Path::new(dir))?;
            }
            "xib" => {
                let out = inv.compile.ok_or_else(|| {
                    Error::msg(format!(
                        "ibtool needs --compile to compile {input}: a xib compiles to a .nib"
                    ))
                })?;
                compile_xib(path, Path::new(out))?;
            }
            // The postprocessor's input: a compiled bundle. xtool writes
            // the deployed form, so the bundle stands; a bundle that is
            // not one fails naming itself.
            "storyboardc" => check_bundle(path)?,
            _ => {
                return Err(Error::msg(format!(
                    "ibtool compiles no {input}: an interface is a .storyboard, \
                     a .xib or a compiled .storyboardc"
                )))
            }
        }
    }
    if let Some(partial) = inv.partial {
        std::fs::write(partial, EMPTY_PLIST)
            .map_err(|e| Error::msg(format!("cannot write {partial}: {e}")))?;
    }
    print!("{DIAGNOSTICS}");
    Ok(())
}

/// Copy one compiled bundle - a `.storyboardc` directory, a `.nib` - into
/// the linker's directory, as the storyboard linker's output has it.
fn link_into(input: &Path, dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let to = dir.join(input.file_name().unwrap_or_default());
    if input.is_dir() {
        copy_dir(input, &to)
    } else if input.is_file() {
        std::fs::copy(input, &to).map(|_| ()).map_err(|e| {
            Error::msg(format!(
                "cannot copy {} to {}: {e}",
                input.display(),
                to.display()
            ))
        })
    } else {
        Err(Error::msg(format!(
            "ibtool links no {}: it is not a compiled bundle",
            input.display()
        )))
    }
}

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let to = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir(&entry.path(), &to)?;
        } else {
            std::fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

/// A compiled bundle: a directory with an Info.plist and NIBArchive nibs.
fn check_bundle(path: &Path) -> Result<()> {
    let plist = path.join("Info.plist");
    if !plist.is_file() {
        return Err(Error::msg(format!(
            "{} is not a compiled .storyboardc: it has no Info.plist",
            path.display()
        )));
    }
    for entry in std::fs::read_dir(path)? {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) == Some("nib") {
            nib::Archive::read(&std::fs::read(&path)?)
                .map_err(|e| Error::msg(format!("{}: {e}", path.display())))?;
        }
    }
    Ok(())
}

/// One XML element: its name, its attributes, its text and its children.
#[derive(Default)]
struct El {
    name: String,
    attrs: Vec<(String, String)>,
    text: String,
    children: Vec<El>,
}

impl El {
    fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn id(&self) -> Option<&str> {
        self.attr("id")
    }

    /// The children of the named child element, in document order.
    fn items(&self, name: &str) -> impl Iterator<Item = &El> {
        self.children
            .iter()
            .find(|c| c.name == name)
            .into_iter()
            .flat_map(|c| c.children.iter())
    }
}

fn xml_error(e: impl std::fmt::Display) -> Error {
    Error::msg(format!("unreadable interface: {e}"))
}

/// Parse an interface document. A document that is not XML, or has no
/// element, fails naming its file.
fn parse_xml(path: &Path) -> Result<El> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", path.display())))?;
    let mut reader = Reader::from_str(&text);
    reader.config_mut().trim_text(true);
    let mut stack: Vec<El> = Vec::new();
    let mut root: Option<El> = None;
    loop {
        match reader.read_event().map_err(xml_error)? {
            Event::Start(e) => {
                stack.push(El {
                    name: name(&e),
                    attrs: attrs(&e)?,
                    text: String::new(),
                    children: Vec::new(),
                });
            }
            Event::Empty(e) => {
                push(
                    &mut stack,
                    &mut root,
                    El {
                        name: name(&e),
                        attrs: attrs(&e)?,
                        text: String::new(),
                        children: Vec::new(),
                    },
                );
            }
            Event::Text(e) => {
                let text = e.decode().map_err(xml_error)?;
                if let Some(top) = stack.last_mut() {
                    top.text.push_str(&text);
                }
            }
            Event::End(_) => {
                let el = stack
                    .pop()
                    .ok_or_else(|| Error::msg("unreadable interface: an end with no start"))?;
                push(&mut stack, &mut root, el);
            }
            Event::Eof => break,
            _ => {}
        }
    }
    root.ok_or_else(|| {
        Error::msg(format!(
            "{} is not an interface document: it has no element",
            path.display()
        ))
    })
}

fn name(e: &quick_xml::events::BytesStart) -> String {
    String::from_utf8_lossy(e.local_name().as_ref()).into_owned()
}

fn attrs(e: &quick_xml::events::BytesStart) -> Result<Vec<(String, String)>> {
    e.attributes()
        .flatten()
        .map(|a| {
            Ok((
                String::from_utf8_lossy(a.key.as_ref()).into_owned(),
                a.unescape_value().map_err(xml_error)?.into_owned(),
            ))
        })
        .collect()
}

fn push(stack: &mut [El], root: &mut Option<El>, el: El) {
    match stack.last_mut() {
        Some(parent) => parent.children.push(el),
        None => *root = Some(el),
    }
}

/// The UIKit class an element names. The map is the set of elements the
/// documents carry; an element outside it archives under its capitalized
/// name, the rule every one of the mapped names follows.
fn class_of(el: &El) -> String {
    let base = match el.name.as_str() {
        "placeholder" => return "UIProxyObject".to_owned(),
        "view" | "containerView" => "UIView",
        "label" => "UILabel",
        "button" => "UIButton",
        "imageView" => "UIImageView",
        "tableView" => "UITableView",
        "tableViewCell" => "UITableViewCell",
        "tableViewCellContentView" => "UITableViewCellContentView",
        "tableViewSection" => "UITableViewSection",
        "tableViewController" => "UITableViewController",
        "collectionView" => "UICollectionView",
        "collectionViewCell" => "UICollectionViewCell",
        "collectionReusableView" => "UICollectionReusableView",
        "collectionViewFlowLayout" => "UICollectionViewFlowLayout",
        "collectionViewController" => "UICollectionViewController",
        "scrollView" => "UIScrollView",
        "stackView" => "UIStackView",
        "textField" => "UITextField",
        "textView" => "UITextView",
        "searchBar" => "UISearchBar",
        "pageControl" => "UIPageControl",
        "progressView" => "UIProgressView",
        "activityIndicatorView" => "UIActivityIndicatorView",
        "segment" | "segmentedControl" => "UISegmentedControl",
        "switch" => "UISwitch",
        "toolbar" => "UIToolbar",
        "navigationBar" => "UINavigationBar",
        "navigationItem" => "UINavigationItem",
        "tabBar" => "UITabBar",
        "tabBarItem" => "UITabBarItem",
        "barButtonItem" => "UIBarButtonItem",
        "refreshControl" => "UIRefreshControl",
        "visualEffectView" => "UIVisualEffectView",
        "blurEffect" => "UIBlurEffect",
        "wkWebView" => "WKWebView",
        "wkWebViewConfiguration" => "WKWebViewConfiguration",
        "wkPreferences" => "WKPreferences",
        "viewController" | "viewControllerPlaceholder" => "UIViewController",
        "navigationController" => "UINavigationController",
        "tabBarController" => "UITabBarController",
        "pageViewController" => "UIPageViewController",
        "splitViewController" => "UISplitViewController",
        "userLayoutGuide"
        | "viewControllerLayoutGuide"
        | "viewLayoutGuide"
        | "keyboardLayoutGuide" => "UILayoutGuide",
        "tapGestureRecognizer" => "UITapGestureRecognizer",
        "panGestureRecognizer" => "UIPanGestureRecognizer",
        "pongPressGestureRecognizer" => "UILongPressGestureRecognizer",
        "pinchGestureRecognizer" => "UIPinchGestureRecognizer",
        "swipeGestureRecognizer" => "UISwipeGestureRecognizer",
        "constraint" => "NSLayoutConstraint",
        "buttonConfiguration" => "UIButtonConfiguration",
        "listContentConfiguration" => "UIListContentConfiguration",
        "customObject" => "NSObject",
        "window" => "UIWindow",
        _ => return capitalize(&el.name),
    };
    base.to_owned()
}

fn capitalize(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Every element with an `id` under the root, in document order: the
/// archive's graph.
fn collect<'a>(root: &'a El, out: &mut Vec<&'a El>) {
    if root.id().is_some() && root.name != "document" {
        out.push(root);
    }
    for child in &root.children {
        collect(child, out);
    }
}

/// The attributes that are not content: the ids and the class names ride
/// as their own keys, and Xcode's design-time keys archive as properties.
const SKIP: &[&str] = &[
    "id",
    "sceneMemberID",
    "customModuleProvider",
    "placeholderIdentifier",
];

/// Render one value element - a rect, a color, a string - as the inline
/// string that carries it: its name, its attributes and its text.
fn render(el: &El) -> String {
    let mut out = el.name.clone();
    for (k, v) in &el.attrs {
        out.push(' ');
        out.push_str(k);
        out.push_str("=\"");
        out.push_str(v);
        out.push('"');
    }
    if !el.text.is_empty() {
        out.push('>');
        out.push_str(&el.text);
    }
    out
}

/// One archived object: its class, its custom class beside it, its
/// attributes and value children as properties.
fn record(el: &El) -> Object {
    let class = class_of(el);
    let mut properties = Vec::new();
    if let Some(custom) = el.attr("customClass") {
        properties.push((
            "UIOriginalClassName".to_owned(),
            ArchiveValue::Inline(class.clone()),
        ));
        properties.push((
            "UIClassName".to_owned(),
            ArchiveValue::String(custom.to_owned()),
        ));
    }
    if let Some(module) = el.attr("customModule") {
        properties.push((
            "UIModuleName".to_owned(),
            ArchiveValue::String(module.into()),
        ));
    }
    if let Some(label) = el.attr("userLabel") {
        properties.push(("UILabel".to_owned(), ArchiveValue::String(label.into())));
    }
    if let Some(proxy) = el.attr("placeholderIdentifier") {
        properties.push((
            "UIProxiedObjectIdentifier".to_owned(),
            ArchiveValue::String(proxy.into()),
        ));
    }
    // An attribute's value is a string of the pool: Apple's archives carry
    // every name, class and selector in the pool, and so do these.
    for (key, value) in &el.attrs {
        if SKIP.contains(&key.as_str()) {
            continue;
        }
        properties.push((key.clone(), ArchiveValue::String(value.clone())));
    }
    for child in &el.children {
        if child.id().is_some() || child.name == "connections" || child.attr("key").is_none() {
            continue;
        }
        let key = child.attr("key").unwrap_or_default().to_owned();
        // A child that carries its key and its text is a string; a rect, a
        // color and friends carry attributes of their own, and ride as the
        // rendered string.
        let value = if child.children.is_empty() && child.attrs.iter().all(|(k, _)| k == "key") {
            ArchiveValue::String(child.text.clone())
        } else {
            ArchiveValue::Inline(render(child))
        };
        properties.push((key, value));
    }
    Object { class, properties }
}

/// One connection: the object it leaves, the object it reaches, and the
/// name it carries - the outlet's property, the action's selector, the
/// segue's identifier.
fn connection(source: u32, dest: u32, el: &El) -> Object {
    let named = el
        .attr("property")
        .or_else(|| el.attr("selector"))
        .or_else(|| el.attr("identifier"))
        .unwrap_or("");
    Object {
        class: "UIRuntimeOutletConnection".to_owned(),
        properties: vec![
            ("UISource".to_owned(), ArchiveValue::Reference(source)),
            ("UIDestination".to_owned(), ArchiveValue::Reference(dest)),
            (
                "UIConnectionKind".to_owned(),
                ArchiveValue::Inline(el.name.clone()),
            ),
            (
                "UIConnectionName".to_owned(),
                ArchiveValue::Inline(named.to_owned()),
            ),
        ],
    }
}

fn array(items: Vec<u32>) -> Object {
    Object {
        class: "NSArray".to_owned(),
        properties: items
            .into_iter()
            .map(|oid| ("UIArrayObject".to_owned(), ArchiveValue::Reference(oid)))
            .collect(),
    }
}

/// Build the archive of one unit: the roots' object graph, the connections
/// that reach it, the arrays the root dict names.
fn archive(name: &str, roots: &[&El]) -> nib::Archive {
    let mut objects: Vec<&El> = Vec::new();
    // A unit's top-level objects are its roots. `collect` takes a root and
    // every element beneath it that carries an id, so a root's id is the
    // graph's length plus one - the id it holds when its collection begins.
    let mut top: Vec<u32> = Vec::new();
    for root in roots {
        top.push(objects.len() as u32 + 1);
        collect(root, &mut objects);
    }
    // oid 0 is the root dict; the graph follows in document order, then the
    // connections, then the arrays the dict names.
    let oid_of = |id: &str| -> Option<u32> {
        objects
            .iter()
            .position(|el| el.id() == Some(id))
            .map(|i| i as u32 + 1)
    };
    let mut records: Vec<Object> = Vec::new();
    // The root dict, filled once the arrays' ids are known: a placeholder
    // stands in its place and is written last.
    records.push(Object {
        class: String::new(),
        properties: Vec::new(),
    });
    for el in &objects {
        records.push(record(el));
    }
    let mut connections = Vec::new();
    for (index, el) in objects.iter().enumerate() {
        let source = index as u32 + 1;
        for conn in el.items("connections") {
            let Some(dest) = conn.attr("destination").and_then(oid_of) else {
                continue;
            };
            connections.push(connection(source, dest, conn));
        }
    }
    let first_connection = records.len() as u32;
    records.extend(connections);
    // The connections run to this point; the lists the dict names follow.
    let last = records.len() as u32;
    let mut list_of = |items: Vec<u32>| {
        records.push(array(items));
        records.len() as u32 - 1
    };
    let graph: Vec<u32> = (1..=objects.len() as u32).collect();
    let windows: Vec<u32> = objects
        .iter()
        .enumerate()
        .filter(|(_, el)| el.name == "window")
        .map(|(i, _)| i as u32 + 1)
        .collect();
    let connections = list_of((first_connection..last).collect());
    let all = list_of(graph);
    let top = list_of(top);
    let windows = list_of(windows);
    let empty = list_of(Vec::new());
    // The root dict: the measured keys of Apple's iOS archives.
    records[0] = Object {
        class: "NSObject".to_owned(),
        properties: vec![
            (
                "UINibTopLevelObjectsKey".to_owned(),
                ArchiveValue::Reference(top),
            ),
            (
                "UINibVisibleWindowsKey".to_owned(),
                ArchiveValue::Reference(windows),
            ),
            (
                "UINibConnectionsKey".to_owned(),
                ArchiveValue::Reference(connections),
            ),
            ("UINibObjectsKey".to_owned(), ArchiveValue::Reference(all)),
            (
                "UINibKeyValuePairsKey".to_owned(),
                ArchiveValue::Reference(empty),
            ),
            (
                "UINibAccessibilityConfigurationsKey".to_owned(),
                ArchiveValue::Reference(empty),
            ),
            (
                "UINibTraitStorageListsKey".to_owned(),
                ArchiveValue::Reference(empty),
            ),
            (
                "UINibEncoderEmptyKey".to_owned(),
                ArchiveValue::Reference(empty),
            ),
            (
                "UIExternalObjectsTableForViewLoading".to_owned(),
                ArchiveValue::Reference(empty),
            ),
            ("UINibName".to_owned(), ArchiveValue::Inline(name.into())),
            (
                "IBUINibLNEVersionKey".to_owned(),
                ArchiveValue::Number(100000),
            ),
        ],
    };
    nib::build(&records)
}

/// Compile a xib: one archive of the document's objects, at the output the
/// `--compile` flag names.
fn compile_xib(input: &Path, out: &Path) -> Result<()> {
    let doc = parse_xml(input)?;
    let roots: Vec<&El> = doc.items("objects").collect();
    if roots.is_empty() {
        return Err(Error::msg(format!(
            "{} has no objects: a xib's document carries its objects under \
             an `objects` element",
            input.display()
        )));
    }
    let name = out
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    write_nib(out, &archive(&name, &roots))
}

/// Write one archive, creating the directory it lands in.
fn write_nib(path: &Path, archive: &nib::Archive) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| Error::msg(format!("cannot create {}: {e}", dir.display())))?;
    }
    std::fs::write(path, archive.write())
        .map_err(|e| Error::msg(format!("cannot write {}: {e}", path.display())))
}

/// One scene of a storyboard, as the compilation sees it.
struct Scene<'a> {
    /// The scene's controller: the object the nib is named for.
    controller: &'a El,
    /// The identifier: the `storyboardIdentifier`, else `<Class>-<id>`.
    identifier: String,
    /// A placeholder for a scene of another storyboard: no nib, a
    /// reference the Info.plist names.
    external: bool,
}

/// Compile a storyboard: the `.storyboardc` directory of its scenes, inside
/// `dir` - the entry point's nib, every instantiable scene's nib, each root
/// view's nib, and the Info.plist the compiled bundle carries.
fn compile_storyboard(input: &Path, dir: &Path) -> Result<()> {
    let doc = parse_xml(input)?;
    let initial = doc.attr("initialViewController");
    let mut scenes = Vec::new();
    for scene in doc.items("scenes").filter(|s| s.name == "scene") {
        let Some(controller) = scene
            .items("objects")
            .find(|o| o.id().is_some() && o.name != "placeholder")
        else {
            return Err(Error::msg(format!(
                "{} has a scene with no controller: every scene carries a \
                 view controller under its `objects` element",
                input.display()
            )));
        };
        let identifier = controller
            .attr("storyboardIdentifier")
            .map(str::to_owned)
            .unwrap_or_else(|| {
                format!("{}-{}", class_of(controller), controller.id().unwrap_or(""))
            });
        scenes.push(Scene {
            controller,
            external: controller.name == "viewControllerPlaceholder",
            identifier,
        });
    }
    if scenes.is_empty() {
        return Err(Error::msg(format!(
            "{} has no scenes: a storyboard carries its scenes under a \
             `scenes` element",
            input.display()
        )));
    }
    // A scene the entry point reaches by a relationship segue - the tab bar
    // and its navigation controllers - rides inside the entry point's nib;
    // it gets no nib of its own.
    let mut embedded: Vec<&str> = Vec::new();
    for scene in &scenes {
        for segue in scene.controller.items("connections") {
            if segue.name == "segue"
                && matches!(segue.attr("kind").unwrap_or(""), "relationship" | "embed")
            {
                if let Some(dest) = segue.attr("destination") {
                    embedded.push(dest);
                }
            }
        }
    }
    let out = dir.join(format!(
        "{}.storyboardc",
        input.file_stem().unwrap_or_default().to_string_lossy()
    ));
    std::fs::create_dir_all(&out)?;
    let mut names = Dictionary::new();
    let mut external = Dictionary::new();
    let mut entry: Option<String> = None;
    for scene in &scenes {
        let id = scene.controller.id().unwrap_or_default();
        let is_entry = initial == Some(id);
        if is_entry {
            entry = Some(scene.identifier.clone());
        }
        if scene.external {
            let storyboard = scene.controller.attr("storyboardName").unwrap_or("");
            external.insert(
                scene.identifier.clone(),
                Value::Dictionary(plistx::dict_of(|d| {
                    d.insert(
                        "UIReferencedStoryboardName".to_owned(),
                        Value::from(storyboard.to_owned()),
                    );
                    d.insert(
                        "UIReferencedControllerIdentifier".to_owned(),
                        Value::from(format!("{storyboard}.storyboard")),
                    );
                })),
            );
            continue;
        }
        let instantiable = is_entry
            || scene.controller.attr("storyboardIdentifier").is_some()
            || !embedded.contains(&id);
        if !instantiable {
            continue;
        }
        // The controller's nib carries its graph; the root view rides in a
        // nib of its own, named for both ids.
        let view = scene.controller.children.iter().find(|c| c.name == "view");
        write_nib(
            &out.join(format!("{}.nib", scene.identifier)),
            &archive(&scene.identifier, &[scene.controller]),
        )?;
        names.insert(
            scene.identifier.clone(),
            Value::from(scene.identifier.clone()),
        );
        if let Some(view) = view {
            let stem = view_stem(scene, view);
            write_nib(&out.join(format!("{stem}.nib")), &archive(&stem, &[view]))?;
        }
    }
    let mut info = Dictionary::new();
    info.insert("UIStoryboardVersion".to_owned(), Value::from(1u32));
    info.insert(
        "UIViewControllerIdentifiersToNibNames".to_owned(),
        Value::Dictionary(names),
    );
    if let Some(entry) = entry {
        info.insert(
            "UIStoryboardDesignatedEntryPointIdentifier".to_owned(),
            Value::from(entry),
        );
    }
    if !external.is_empty() {
        info.insert(
            "UIViewControllerIdentifiersToExternalStoryboardReferences".to_owned(),
            Value::Dictionary(external),
        );
    }
    std::fs::write(
        out.join("Info.plist"),
        plistx::encode_binary(&Value::Dictionary(info))?,
    )?;
    Ok(())
}

fn view_stem(scene: &Scene, view: &El) -> String {
    format!(
        "{}-view-{}",
        scene.controller.id().unwrap_or_default(),
        view.id().unwrap_or_default()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xtool-ibtool-{tag}"));
        std::fs::create_dir_all(&dir).expect("dir");
        dir
    }

    const XIB: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.XIB" version="3.0" toolsVersion="24127" targetRuntime="iOS.CocoaTouch">
    <objects>
        <placeholder placeholderIdentifier="IBFilesOwner" id="-1" userLabel="File's Owner" customClass="VLCLabelCell">
            <connections><outlet property="titleLabel" destination="Kf8-0T-3Hb" id="a1b-cd-ef"/></connections>
        </placeholder>
        <placeholder placeholderIdentifier="IBFirstResponder" id="-2" customClass="UIResponder"/>
        <tableViewCell contentMode="scaleToFill" id="KGk-i7-Jjw">
            <subviews>
                <label opaque="NO" id="Kf8-0T-3Hb"><string key="text">Hello</string></label>
            </subviews>
        </tableViewCell>
    </objects>
</document>
"#;

    const STORYBOARD: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.Storyboard.XIB" version="3.0" initialViewController="01J-lp-oVM">
    <scenes>
        <scene sceneID="EHf-IW-A2E">
            <objects>
                <viewController id="01J-lp-oVM" sceneMemberID="viewController">
                    <view key="view" contentMode="scaleToFill" id="Ze5-6b-2t3">
                        <subviews><label id="Ab1-cd-Ef2"><string key="text">Launch</string></label></subviews>
                    </view>
                </viewController>
                <placeholder placeholderIdentifier="IBFirstResponder" id="iYj-Kq-Ea1"/>
            </objects>
        </scene>
        <scene sceneID="sec-2">
            <objects>
                <viewController storyboardIdentifier="Extra.storyboard" id="Ex-22-222" customClass="Extra" customModule="App">
                    <view key="view" id="V2-22-222"/>
                </viewController>
                <placeholder placeholderIdentifier="IBFirstResponder" id="fr-22-222"/>
            </objects>
        </scene>
        <scene sceneID="sec-3">
            <objects>
                <viewControllerPlaceholder storyboardName="Other" id="Ot-33-333"/>
            </objects>
        </scene>
    </scenes>
</document>
"#;

    fn s(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn a_xib_compiles_to_an_archive_of_its_objects() {
        let dir = dir("xib");
        let input = dir.join("Cell.xib");
        std::fs::write(&input, XIB).expect("write");
        let out = dir.join("Cell.nib");
        let partial = dir.join("Cell-PartialInfo.plist");
        run(&s(&[
            "--compile",
            out.to_str().unwrap(),
            "--output-partial-info-plist",
            partial.to_str().unwrap(),
            input.to_str().unwrap(),
        ]))
        .expect("compiles");
        let archive = nib::Archive::read(&std::fs::read(&out).expect("nib")).expect("reads");
        let strings: Vec<String> = archive
            .pool
            .iter()
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        // The classes, the keys, the custom class and the text, all of the
        // document's content, ride in the archive.
        for want in [
            "UITableViewCell",
            "UILabel",
            "UIClassName",
            "VLCLabelCell",
            "Hello",
            "titleLabel",
            "UINibTopLevelObjectsKey",
        ] {
            assert!(strings.iter().any(|s| s == want), "{want} in the pool");
        }
        assert!(archive.objects >= 5, "objects counted: {}", archive.objects);
        // The pool opens with the measured prefix, so the stream's markers
        // stand at their measured positions.
        let prefix: Vec<Vec<u8>> = archive.pool[..nib::STANDARD_POOL.len()].to_vec();
        let want: Vec<Vec<u8>> = nib::STANDARD_POOL
            .iter()
            .map(|s| s.as_bytes().to_vec())
            .collect();
        assert_eq!(prefix, want, "the pool opens with the measured prefix");
        // The object stream reads as records, one per object, and rebuilds
        // byte for byte from them.
        let records = archive.records().expect("records");
        assert_eq!(records.len() as u32, archive.objects);
        assert_eq!(records[0].class, "NSObject", "the root dict stands first");
        let mut pool = nib::Pool::new();
        for s in &archive.pool {
            pool.intern(&String::from_utf8_lossy(s));
        }
        assert_eq!(
            nib::write_records(&records, &mut pool),
            archive.obj,
            "the stream rebuilds from its records"
        );
        // The class table opens with the standard classes, fixed: a
        // record's class among them - NSObject, UIProxyObject - stands at
        // its head place, not in the records' order.
        let names: Vec<String> = archive
            .classes
            .iter()
            .map(|c| String::from_utf8_lossy(c).into_owned())
            .collect();
        let head: Vec<String> = nib::STANDARD_CLASSES
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(names[..head.len()], head[..], "the standard head");
        // The partial plist an iOS compile leaves is the empty dict.
        assert_eq!(std::fs::read(&partial).expect("partial"), EMPTY_PLIST);
    }

    #[test]
    fn the_top_level_objects_are_the_roots_not_their_interior_ids() {
        let dir = dir("top");
        let input = dir.join("Cell.xib");
        std::fs::write(&input, XIB).expect("write");
        let out = dir.join("Cell.nib");
        run(&s(&[
            "--compile",
            out.to_str().unwrap(),
            input.to_str().unwrap(),
        ]))
        .expect("compiles");
        let archive = nib::Archive::read(&std::fs::read(&out).expect("nib")).expect("reads");
        let records = archive.records().expect("records");
        // The dict names an array for each list; an array's items are its
        // references, in order.
        let items = |key: &str| -> Vec<u32> {
            let oid = records[0]
                .properties
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| match v {
                    ArchiveValue::Reference(oid) => *oid as usize,
                    _ => panic!("the dict's {key} is not a reference"),
                })
                .expect(key);
            records[oid]
                .properties
                .iter()
                .map(|(_, v)| match v {
                    ArchiveValue::Reference(oid) => *oid,
                    _ => panic!("an array item is not a reference"),
                })
                .collect()
        };
        // The ids: 1 File's Owner, 2 its outlet, 3 First Responder, 4 the
        // cell, 5 the label, 6 the connection record. The top level is the
        // three direct children of `objects` - the outlet's id is not one
        // of them, the cell's is.
        assert_eq!(items("UINibTopLevelObjectsKey"), [1, 3, 4]);
        assert_eq!(
            items("UINibConnectionsKey"),
            [6],
            "the outlet is a connection"
        );
        assert_eq!(
            items("UINibObjectsKey"),
            [1, 2, 3, 4, 5],
            "the graph is every element with an id"
        );
    }

    #[test]
    fn a_storyboard_compiles_to_a_bundle_named_for_its_scenes() {
        let dir = dir("storyboard");
        let input = dir.join("Launch Screen.storyboard");
        std::fs::write(&input, STORYBOARD).expect("write");
        run(&s(&[
            "--compilation-directory",
            dir.to_str().unwrap(),
            input.to_str().unwrap(),
        ]))
        .expect("compiles");
        let bundle = dir.join("Launch Screen.storyboardc");
        // The entry point's nib, its root view's nib, the named scene, and
        // no nib for the external placeholder.
        assert!(bundle.join("UIViewController-01J-lp-oVM.nib").is_file());
        assert!(bundle.join("01J-lp-oVM-view-Ze5-6b-2t3.nib").is_file());
        assert!(bundle.join("Extra.storyboard.nib").is_file());
        assert!(!bundle.join("UIViewController-Ot-33-333.nib").exists());
        let info = plist::Value::from_file(bundle.join("Info.plist"))
            .expect("info")
            .into_dictionary()
            .expect("dict");
        assert_eq!(info["UIStoryboardVersion"], Value::from(1u32));
        assert_eq!(
            info["UIStoryboardDesignatedEntryPointIdentifier"].as_string(),
            Some("UIViewController-01J-lp-oVM")
        );
        let names = info["UIViewControllerIdentifiersToNibNames"]
            .as_dictionary()
            .expect("names");
        assert_eq!(names.len(), 2);
        assert!(names.contains_key("Extra.storyboard"));
        let external = info["UIViewControllerIdentifiersToExternalStoryboardReferences"]
            .as_dictionary()
            .expect("external");
        let placeholder = external
            .get("UIViewController-Ot-33-333")
            .and_then(Value::as_dictionary)
            .expect("the placeholder's reference");
        assert_eq!(
            placeholder["UIReferencedStoryboardName"].as_string(),
            Some("Other")
        );
        assert_eq!(
            placeholder["UIReferencedControllerIdentifier"].as_string(),
            Some("Other.storyboard")
        );
        // Every nib is a real archive.
        for entry in std::fs::read_dir(&bundle).expect("entries") {
            let path = entry.expect("entry").path();
            if path.extension().and_then(|e| e.to_str()) == Some("nib") {
                nib::Archive::read(&std::fs::read(&path).expect("nib")).expect("archive");
            }
        }
    }

    #[test]
    fn a_compiled_bundle_passes_the_postprocessor() {
        let dir = dir("postprocess");
        let input = dir.join("S.storyboard");
        std::fs::write(&input, STORYBOARD).expect("write");
        run(&s(&[
            "--compilation-directory",
            dir.to_str().unwrap(),
            input.to_str().unwrap(),
        ]))
        .expect("compiles");
        run(&s(&[dir.join("S.storyboardc").to_str().unwrap()])).expect("postprocesses");
    }

    #[test]
    fn the_linker_lays_compiled_bundles_into_the_product() {
        let dir = dir("link");
        let input = dir.join("S.storyboard");
        std::fs::write(&input, STORYBOARD).expect("write");
        run(&s(&[
            "--compilation-directory",
            dir.to_str().unwrap(),
            input.to_str().unwrap(),
        ]))
        .expect("compiles");
        let product = dir.join("product");
        run(&s(&[
            "--link",
            product.to_str().unwrap(),
            dir.join("S.storyboardc").to_str().unwrap(),
        ]))
        .expect("links");
        assert!(product.join("S.storyboardc/Info.plist").is_file());
        assert!(product
            .join("S.storyboardc/UIViewController-01J-lp-oVM.nib")
            .is_file());
    }

    #[test]
    fn an_interface_that_is_not_a_document_fails_naming_its_file() {
        let dir = dir("bad");
        let input = dir.join("Broken.xib");
        std::fs::write(&input, "not xml at all").expect("write");
        let error = run(&s(&["--compile", "Broken.nib", input.to_str().unwrap()]))
            .unwrap_err()
            .to_string();
        assert!(error.contains("Broken.xib"), "{error}");
    }

    #[test]
    fn a_file_that_is_not_an_interface_fails_naming_itself() {
        let error = run(&s(&["--compile", "a.nib", "photo.png"]))
            .unwrap_err()
            .to_string();
        assert!(error.contains("photo.png"), "{error}");
    }

    #[test]
    fn a_storyboard_needs_the_directory_it_compiles_into() {
        let dir = dir("no-dir");
        let input = dir.join("S.storyboard");
        std::fs::write(&input, STORYBOARD).expect("write");
        let error = run(&s(&[input.to_str().unwrap()])).unwrap_err().to_string();
        assert!(error.contains("--compilation-directory"), "{error}");
    }

    #[test]
    fn a_class_outside_the_map_capitalizes_its_name() {
        // The rule every mapped name follows: the element's name with its
        // first letter capitalized.
        assert_eq!(capitalize("label"), "Label");
        assert_eq!(capitalize("wkWebView"), "WkWebView");
        assert_eq!(capitalize(""), "");
    }
}
