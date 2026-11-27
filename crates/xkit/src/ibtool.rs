//! The interface compiler: a xib to a `.nib`, a storyboard to a
//! `.storyboardc`, in the container [`crate::nib`] measures.
//!
//! Xcode compiles every storyboard scene, and every xib, with `ibtool`
//! ([`crate::nib`] for the container). swift-build's specs are the naming
//! contract: `com.apple.xcode.tools.ibtool.compiler` compiles a xib to
//! `<base>.nib`, and `com.apple.xcode.tools.ibtool.storyboard.compiler`
//! compiles a storyboard to `<base>.storyboardc` in the directory
//! `--compilation-directory` names; `--output-partial-info-plist` writes the
//! extra keys the build merges into the bundle's plist. This compiler adds
//! no bundle keys for an interface resource.
//!
//! Runtime objects are encoded with UIKit's NSCoder keys and value types,
//! rather than XML attribute names. `objects` contains that mapping, checked
//! against nibs Xcode compiles. Outlets, events and segue templates
//! are separate objects with references to their source and destination.
//! Storyboard scene placeholders receive their controller through an outlet;
//! scene metadata and segue destinations use the emitted nib identifiers.
//!
//! The binary encoding is the counted object, key, value and class tables in
//! [`crate::nib`]. A valid binary container and a valid UIKit object graph are
//! separate requirements; a reader/writer round trip only tests the former.

use std::path::Path;

use plist::{Dictionary, Value};
use quick_xml::events::Event;
use quick_xml::reader::Reader;

use crate::nib;
mod objects;
use crate::plistx;
use crate::{Error, Result};
use objects::{archive, archive_scene};

/// The compiler's own version.
pub const IBTOOL_VERSION: &str = "ibtool version xtool-1.0\n";

/// The partial bundle plist: this compiler adds no interface-specific keys.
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
    // CocoaPods' resources script names the SDK's path.
    "--sdk",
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
    module: Option<&'a str>,
    inputs: Vec<&'a str>,
}

fn parse(args: &[String]) -> Result<Invocation<'_>> {
    let mut inv = Invocation {
        compile: None,
        directory: None,
        link: None,
        partial: None,
        module: None,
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
                "--module" => inv.module = Some(value),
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
            // Into the directory Xcode names, or - CocoaPods' resources
            // script - to the `.storyboardc` `--compile` names.
            "storyboard" => {
                let out = match (inv.directory, inv.compile) {
                    (Some(dir), _) => Path::new(dir).join(format!(
                        "{}.storyboardc",
                        path.file_stem().unwrap_or_default().to_string_lossy()
                    )),
                    (None, Some(out)) => std::path::PathBuf::from(out),
                    (None, None) => {
                        return Err(Error::msg(format!(
                            "ibtool needs --compilation-directory or --compile to compile \
                             {input}: a storyboard compiles to a .storyboardc"
                        )))
                    }
                };
                compile_storyboard(path, &out, inv.module.unwrap_or(""))?;
            }
            "xib" => {
                let out = inv.compile.ok_or_else(|| {
                    Error::msg(format!(
                        "ibtool needs --compile to compile {input}: a xib compiles to a .nib"
                    ))
                })?;
                compile_xib(path, Path::new(out), inv.module.unwrap_or(""))?;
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
                let text = e.xml10_content();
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
    let mut root = root.ok_or_else(|| {
        Error::msg(format!(
            "{} is not an interface document: it has no element",
            path.display()
        ))
    })?;
    name_content_views(&mut root, &mut 0);
    Ok(root)
}

/// An id for each cell content view the document left without one. A xib
/// saved by Xcode 9 writes a collection view cell's content view as
/// `<view key="contentView">` with no id, as VLC's `VLCLabelCell.xib` does;
/// without one it is no object of the nib, and the label inside it hangs
/// from nothing, freed once the nib loads, its weak outlet nil.
fn name_content_views(el: &mut El, count: &mut usize) {
    if el.attr("key") == Some("contentView") && el.id().is_none() {
        el.attrs
            .push(("id".into(), format!("xtool-contentView-{count}")));
        *count += 1;
    }
    for child in &mut el.children {
        name_content_views(child, count);
    }
}

fn name(e: &quick_xml::events::BytesStart) -> String {
    e.local_name().as_ref().to_owned()
}

fn attrs(e: &quick_xml::events::BytesStart) -> Result<Vec<(String, String)>> {
    e.attributes()
        .flatten()
        .map(|a| {
            Ok((
                a.key.as_ref().to_owned(),
                a.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                    .map_err(xml_error)?
                    .into_owned(),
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
        // A collection view cell's content view is a plain view.
        "collectionViewCellContentView" => "UIView",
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
        "stepper" => "UIStepper",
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
        // Deprecated, but UIKit still has it, and a pod's storyboard - ADAL's
        // sign-in, in VLC - still names it.
        "webView" => "UIWebView",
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

/// Compile a xib: one archive of the document's objects, at the output the
/// `--compile` flag names.
fn compile_xib(input: &Path, out: &Path, module: &str) -> Result<()> {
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
    write_nib(out, &archive(&name, &roots, module))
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

/// Compile a storyboard: the `.storyboardc` directory of its scenes, at
/// `out` - the entry point's nib, every instantiable scene's nib, each root
/// view's nib, and the Info.plist the compiled bundle carries.
fn compile_storyboard(input: &Path, out: &Path, module: &str) -> Result<()> {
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
    std::fs::create_dir_all(out)?;
    let mut names = Dictionary::new();
    let mut external = Dictionary::new();
    let mut entry: Option<String> = None;
    let scene_names: Vec<_> = scenes
        .iter()
        .map(|scene| {
            (
                scene.controller.id().unwrap_or_default().to_owned(),
                scene.identifier.clone(),
            )
        })
        .collect();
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
            &archive_scene(&scene.identifier, scene.controller, module, &scene_names),
        )?;
        names.insert(
            scene.identifier.clone(),
            Value::from(scene.identifier.clone()),
        );
        if let Some(view) = view {
            let stem = view_stem(scene, view);
            write_nib(
                &out.join(format!("{stem}.nib")),
                &archive(&stem, &[view], module),
            )?;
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
        let records = archive.records().unwrap();
        assert_eq!(records[0].class, "NSObject");
        assert!(records.iter().any(|r| r.class == "UITableViewCell"));
        let label = records.iter().find(|r| r.class == "UILabel").unwrap();
        let text = &label
            .properties
            .iter()
            .find(|(k, _)| k == "UIText")
            .unwrap()
            .1;
        assert_eq!(archive.string(text), Some("Hello"));
        let connection = records
            .iter()
            .find(|r| r.class == "UIRuntimeOutletConnection")
            .unwrap();
        let name = &connection
            .properties
            .iter()
            .find(|(k, _)| k == "UILabel")
            .unwrap()
            .1;
        assert_eq!(archive.string(name), Some("titleLabel"));
        // The partial plist an iOS compile leaves is the empty dict.
        assert_eq!(std::fs::read(&partial).expect("partial"), EMPTY_PLIST);
    }

    /// iSH's terminal: the controller collects its bar buttons, and a view
    /// adds a recognizer to its gesture recognizers. Each property is one
    /// collection connection, its destination the array of every object
    /// the elements name - not an object of a class `OutletCollection`,
    /// which no app has and which fails the storyboard's load.
    #[test]
    fn an_outlet_collection_is_one_connection_to_an_array() {
        let dir = dir("collection");
        let input = dir.join("Bar.xib");
        std::fs::write(
            &input,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.XIB" version="3.0" targetRuntime="iOS.CocoaTouch">
    <objects>
        <placeholder placeholderIdentifier="IBFilesOwner" id="-1" customClass="Terminal">
            <connections>
                <outletCollection property="barButtons" destination="Tab-00-001" id="c01-00-001"/>
                <outletCollection property="barButtons" destination="Esc-00-002" id="c02-00-002"/>
            </connections>
        </placeholder>
        <view id="Bar-00-000">
            <subviews>
                <button id="Tab-00-001"/>
                <button id="Esc-00-002"/>
                <stepper id="Stp-00-004"/>
                <webView id="Web-00-007"/>
                <collectionViewCell id="Cel-00-005">
                    <collectionViewCellContentView key="contentView" id="Cnt-00-006"/>
                </collectionViewCell>
            </subviews>
            <connections>
                <outletCollection property="gestureRecognizers" destination="Lp-00-0003" appends="YES" id="c03-00-003"/>
            </connections>
        </view>
        <pongPressGestureRecognizer id="Lp-00-0003"/>
    </objects>
</document>
"#,
        )
        .expect("write");
        let out = dir.join("Bar.nib");
        run(&s(&[
            "--compile",
            out.to_str().unwrap(),
            input.to_str().unwrap(),
        ]))
        .expect("compiles");
        let archive = nib::Archive::read(&std::fs::read(&out).expect("nib")).expect("reads");
        let records = archive.records().unwrap();
        // Every class is one UIKit has: a stepper is a `UIStepper`, a web
        // view a `UIWebView`, a cell's content view a plain view.
        for missing in [
            "OutletCollection",
            "Stepper",
            "CollectionViewCellContentView",
            "WebView",
        ] {
            assert!(!records.iter().any(|r| r.class == missing), "{missing}");
        }
        assert!(records.iter().any(|r| r.class == "UIStepper"));
        assert!(records.iter().any(|r| r.class == "UIWebView"));
        let get = |record: &nib::Object, key: &str| {
            record
                .properties
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
                .unwrap_or_else(|| panic!("no {key}"))
        };
        let collection = |label: &str| {
            records
                .iter()
                .find(|r| {
                    r.class == "UIRuntimeOutletCollectionConnection"
                        && archive.string(&get(r, "UILabel")) == Some(label)
                })
                .unwrap_or_else(|| panic!("no collection for {label}"))
        };
        let classes = |record: &nib::Object| -> Vec<String> {
            let nib::Value::Reference(array) = get(record, "UIDestination") else {
                panic!("the destination is not a reference");
            };
            let array = &records[array as usize];
            assert_eq!(array.class, "NSArray");
            array
                .properties
                .iter()
                .filter_map(|(_, v)| match v {
                    nib::Value::Reference(id) => Some(records[*id as usize].class.clone()),
                    _ => None,
                })
                .collect()
        };

        let buttons = collection("barButtons");
        assert_eq!(classes(buttons), ["UIButton", "UIButton"]);
        assert_eq!(
            archive.string(&get(buttons, "runtimeCollectionClassName")),
            Some("NSArray")
        );
        assert_eq!(
            get(buttons, "addsContentToExistingCollection"),
            nib::Value::Bool(false)
        );
        let recognizers = collection("gestureRecognizers");
        assert_eq!(classes(recognizers), ["UILongPressGestureRecognizer"]);
        assert_eq!(
            get(recognizers, "addsContentToExistingCollection"),
            nib::Value::Bool(true)
        );
    }

    /// VLC's `VLCLabelCell.xib`, saved by Xcode 9: the cell's content view
    /// carries no id. The content view is the cell's first subview and its
    /// `UIContentView`, and the label is the content view's subview, held
    /// there when the nib has loaded and its weak outlet reads it.
    #[test]
    fn a_cells_content_view_holds_its_subviews() {
        let dir = dir("cell-content");
        let input = dir.join("LabelCell.xib");
        std::fs::write(
            &input,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<document type="com.apple.InterfaceBuilder3.CocoaTouch.XIB" version="3.0" targetRuntime="iOS.CocoaTouch">
    <objects>
        <placeholder placeholderIdentifier="IBFilesOwner" id="-1"/>
        <collectionViewCell reuseIdentifier="LabelCell" id="2CI-9N-dP3">
            <rect key="frame" x="0.0" y="0.0" width="74" height="70"/>
            <view key="contentView" opaque="NO" clipsSubviews="YES">
                <rect key="frame" x="0.0" y="0.0" width="74" height="70"/>
                <subviews>
                    <label text="Label" id="rwk-fy-4KB">
                        <rect key="frame" x="0.0" y="25" width="74" height="20"/>
                    </label>
                </subviews>
            </view>
            <connections>
                <outlet property="iconLabel" destination="rwk-fy-4KB" id="76s-nG-weE"/>
            </connections>
        </collectionViewCell>
    </objects>
</document>
"#,
        )
        .expect("write");
        let out = dir.join("LabelCell.nib");
        run(&s(&[
            "--compile",
            out.to_str().unwrap(),
            input.to_str().unwrap(),
        ]))
        .expect("compiles");
        let archive = nib::Archive::read(&std::fs::read(&out).expect("nib")).expect("reads");
        let records = archive.records().unwrap();
        let get = |record: &nib::Object, key: &str| {
            record
                .properties
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
                .unwrap_or_else(|| panic!("{} has no {key}", record.class))
        };
        let subviews = |record: &nib::Object| -> Vec<u32> {
            let nib::Value::Reference(array) = get(record, "UISubviews") else {
                panic!("the subviews are not a reference");
            };
            records[array as usize]
                .properties
                .iter()
                .filter_map(|(_, v)| match v {
                    nib::Value::Reference(id) => Some(*id),
                    _ => None,
                })
                .collect()
        };
        let cell = records
            .iter()
            .find(|r| r.class == "UICollectionViewCell")
            .expect("the cell");
        let nib::Value::Reference(content) = get(cell, "UIContentView") else {
            panic!("the content view is not a reference");
        };
        assert_eq!(subviews(cell), [content]);
        let content = &records[content as usize];
        assert_eq!(content.class, "UIView");
        let [label] = subviews(content)[..] else {
            panic!("the content view holds one subview");
        };
        assert_eq!(records[label as usize].class, "UILabel");
        assert_eq!(
            archive.string(&get(cell, "UIReuseIdentifier")),
            Some("LabelCell")
        );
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
                    crate::nib::Value::Reference(oid) => *oid as usize,
                    _ => panic!("the dict's {key} is not a reference"),
                })
                .expect(key);
            records[oid]
                .properties
                .iter()
                .filter(|(k, _)| k == "UINibEncoderEmptyKey")
                .map(|(_, v)| match v {
                    crate::nib::Value::Reference(oid) => *oid,
                    _ => panic!("an array item is not a reference"),
                })
                .collect()
        };
        // IDs 1 and 2 are the proxies, 3 is the cell, 4 its label. The
        // subviews array is 5 and the outlet connection is 6. Connections
        // are separate runtime records, not XML nodes in the view graph.
        assert_eq!(items("UINibTopLevelObjectsKey"), [1, 2, 3]);
        assert_eq!(
            items("UINibConnectionsKey"),
            [6],
            "the outlet is a connection"
        );
        assert_eq!(
            items("UINibObjectsKey"),
            [1, 2, 3, 4],
            "the view graph excludes connection records"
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
