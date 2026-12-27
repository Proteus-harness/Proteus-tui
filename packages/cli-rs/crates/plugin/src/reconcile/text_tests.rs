use super::*;
use opencode_plugin_abi::v2::PartRef;

#[derive(Clone, Copy)]
enum Kind {
    Markdown,
    Code,
    Diff,
}

impl Kind {
    fn node(self, source: Source) -> Node {
        match self {
            Self::Markdown => Node::Markdown { id: Some("markdown".into()), source },
            Self::Code => Node::Code {
                id: Some("code".into()),
                content: source,
                filetype: None,
                numbers: false,
                layout: abi::Layout::default(),
            },
            Self::Diff => Node::diff(source).with_id("diff"),
        }
    }

    fn payload(self, text: &str, rows: usize) -> Rc<str> {
        if matches!(self, Self::Diff) {
            format!("--- /dev/null\n+++ b/example\n@@ -0,0 +1,{rows} @@\n{}", format!("+{text}\n").repeat(rows)).into()
        } else {
            format!("{text}\n").repeat(rows).into()
        }
    }
}

const KINDS: [Kind; 3] = [Kind::Markdown, Kind::Code, Kind::Diff];

fn with_host(source: &dyn Fn(&Source) -> Option<Rc<str>>, run: impl FnOnce(&crate::tests::TestHost, &Env<'_>, &View)) {
    let host = crate::tests::host();
    let theme = host.theme();
    let act: Act = Rc::new(|_| ());
    let measure_source = |input: &Source| source(input).map_or_else(Measure::default, |text| measure(&text));
    let env = Env {
        host: host.as_ref(),
        theme: &theme,
        act: &act,
        slot: &|_| None,
        source,
        measure: &measure_source,
        content: &|handle| handle == ContentRef(7),
        dropped: &|_| false,
        image: &|_| Picture::Pending,
        full: false,
        draw: None,
        owner: None,
        plugin: Some("literal-ownership-test"),
        item: false,
        fence: None,
    };
    let root = View::new(host.app()).width(Length::Percent(100.0));
    host.app.root().add(&root);
    run(host.as_ref(), &env, &root);
}

#[test]
fn allowed_literals_do_not_retain_a_second_copy() {
    let payloads = ["M", "C", "D"].map(|prefix| format!("{prefix}{}", "x".repeat(18999)));
    let resolved = std::array::from_fn::<_, 3, _>(|i| KINDS[i].payload(&payloads[i], 48));
    let nodes = std::array::from_fn::<_, 3, _>(|i| KINDS[i].node(Source::Text(resolved[i].to_string())));
    let bytes = resolved.iter().map(|text| text.len()).sum::<usize>();
    assert!(resolved.iter().all(|text| text.len() <= limits::Limits::default().text as usize));
    assert!(bytes > 2 * 1024 * 1024);
    let source = |source: &Source| match source {
        Source::Text(text) => resolved.iter().find(|copy| text == copy.as_ref()).cloned(),
        _ => None,
    };
    with_host(&source, |host, env, root| {
        let mut tree = Tree::default();
        tree.apply(env, root, &nodes).unwrap();
        assert_eq!(tree.nodes.len(), 3);
        assert!(tree.rows <= limits::Limits::default().rows);
        host.app.render();
        assert_eq!(resolved.each_ref().map(Rc::strong_count), [1; 3]);
        let mounted_literal_pointers = |tree: &Tree| {
            let mut pointers = Vec::new();
            tree.each_source(&mut |source| match source {
                Source::Text(text) => {
                    let i = pointers.len();
                    assert_eq!(text, resolved[i].as_ref());
                    pointers.push(text.as_ptr());
                }
                _ => panic!("expected literal source"),
            });
            pointers
        };
        let first = mounted_literal_pointers(&tree);
        assert_eq!(first.len(), 3);
        tree.apply(env, root, &nodes).unwrap();
        assert_eq!(mounted_literal_pointers(&tree), first);
        eprintln!("retained snapshot bytes beyond the mounted source: {bytes} -> 0");
    });
}

#[test]
fn same_text_rebinds_literal_handle_and_dynamic_snapshots() {
    for kind in KINDS {
        let first = kind.payload("visible-first", 1);
        let second = kind.payload("visible-second", 1);
        let output = RefCell::new(first.clone());
        let source = |source: &Source| match source {
            Source::Text(text) if text != "host-override" => Some(Rc::from(text.as_str())),
            Source::Text(_) => Some(second.clone()),
            Source::Content(_) => Some(first.clone()),
            Source::PartOutput(_) => Some(output.borrow().clone()),
        };
        with_host(&source, |host, env, root| {
            let mut tree = Tree::default();
            let literal = kind.node(Source::Text(first.to_string()));
            let id = literal.id().unwrap().to_owned();
            let apply = |tree: &mut Tree, node: &Node| {
                tree.apply(env, root, std::slice::from_ref(node)).unwrap();
                host.app.render().text()
            };
            assert!(apply(&mut tree, &literal).contains("visible-first"));
            let expected = Rc::strong_count(&first);
            let before = work();
            assert!(apply(&mut tree, &kind.node(Source::Content(ContentRef(7)))).contains("visible-first"));
            assert_eq!(Rc::strong_count(&first), expected + 1);
            assert!(apply(&mut tree, &literal).contains("visible-first"));
            assert_eq!(Rc::strong_count(&first), expected);
            let part = PartRef { session: "test-session".into(), part: "call_test".into() };
            assert!(apply(&mut tree, &kind.node(Source::PartOutput(part))).contains("visible-first"));
            assert!(!tree.is_static());
            assert_eq!(work().since(before).set, 0);

            *output.borrow_mut() = second.clone();
            assert!(apply(&mut tree, &Node::Keep { key: id.clone() }).contains("visible-second"));
            assert!(apply(&mut tree, &kind.node(Source::Text("host-override".into()))).contains("visible-second"));
            assert!(tree.is_static());
            assert!(apply(&mut tree, &Node::Keep { key: id }).contains("visible-second"));
        });
    }
}
