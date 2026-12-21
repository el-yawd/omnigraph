//! URI helpers of `omnigraph-storage`.
//! - `redacted_storage_uri`: "A storage location for diagnostics, without userinfo, query
//!   or fragment".
//! - `normalize_root_uri` is a normal form: normalizing twice changes nothing.

use ephyra::{gens, Arbitrary};
use omnigraph_storage::{join_uri, normalize_root_uri, redacted_storage_uri};

// `file` URLs have no userinfo: their authority text is a path, so it is not here.
const SCHEMES: &[&str] = &["s3", "gs", "az", "http", "https", "abfss", "memory"];
// Characters userinfo can hold unescaped or that a parser might mis-split; never '/', '?', '#' or '\\',
// which end the authority, so their text is a host or path, not a credential.
const SECRET_CHARS: &[char] = &['A', 'z', '9', '+', '@', '=', '%', '!', '$', '&', '\'', '(', ')', '*', ',', ';', ':', '~', '-', '.', '_', '[', '\t', ' ', '"', '<', '^', '`', '{', '|'];
const SEGS: &[&str] = &["root", "a", "b.omni", "x y", "%41", "..", ".", "", "é", "a:b"];

#[derive(Clone, Debug, Arbitrary)]
struct Creds {
    #[ephyra(gen = gens::int(0usize..=6))]
    scheme: usize,
    #[ephyra(gen = gens::vec(gens::int(0usize..=29)).len(0..=6))]
    user: Vec<usize>,
    #[ephyra(gen = gens::vec(gens::int(0usize..=29)).len(6..=12))]
    secret: Vec<usize>,
    with_password: bool,
    #[ephyra(gen = gens::vec(gens::int(0usize..=9)).len(0..=3))]
    path: Vec<usize>,
    #[ephyra(gen = gens::int(0usize..=3))]
    place: usize,
}

fn chars(ix: &[usize]) -> String {
    ix.iter().map(|i| SECRET_CHARS[*i % SECRET_CHARS.len()]).collect()
}

#[ephyra::test(tests = 20000)]
fn redaction_removes_userinfo_query_and_fragment(c: Creds) {
    let scheme = SCHEMES[c.scheme % SCHEMES.len()];
    // A marker no other part of the URI contains.
    let secret = format!("SeCrEt{}", chars(&c.secret));
    let path: String = c.path.iter().map(|i| format!("/{}", SEGS[*i % SEGS.len()])).collect();
    let user = chars(&c.user);
    let uri = match c.place % 4 {
        0 if c.with_password => format!("{scheme}://{user}:{secret}@bucket{path}"),
        0 => format!("{scheme}://{secret}@bucket{path}"),
        1 => format!("{scheme}://bucket{path}?sig={secret}"),
        2 => format!("{scheme}://bucket{path}#{secret}"),
        _ => format!("{scheme}://{user}@bucket{path}?a=1&token={secret}#f"),
    };
    let shown = redacted_storage_uri(&uri);
    // The parts the URL parser could take apart must be gone. Compare on the marker
    // prefix too, in case the parser percent-encodes the rest.
    assert!(
        !shown.contains("SeCrEt") && !shown.contains("SeCrE"),
        "secret survives redaction:\n  uri:   {uri:?}\n  shown: {shown:?}"
    );
}

#[derive(Clone, Debug, Arbitrary)]
struct Root {
    #[ephyra(gen = gens::int(0usize..=3))]
    kind: usize,
    #[ephyra(gen = gens::vec(gens::int(0usize..=9)).len(1..=4))]
    segs: Vec<usize>,
    #[ephyra(gen = gens::int(0usize..=3))]
    trailing: usize,
}

#[ephyra::test(tests = 20000)]
fn normalized_roots_are_fixed_points(r: Root) {
    let path: Vec<&str> = r.segs.iter().map(|i| SEGS[*i % SEGS.len()]).collect();
    let tail = "/".repeat(r.trailing);
    let uri = match r.kind {
        0 => format!("s3://bucket/{}{tail}", path.join("/")),
        1 => format!("gs://bucket/{}{tail}", path.join("/")),
        2 => format!("/tmp/omnigraph-ephyra-uri/{}{tail}", path.join("/")),
        _ => format!("file:///tmp/omnigraph-ephyra-uri/{}{tail}", path.join("/")),
    };
    let Ok(once) = normalize_root_uri(&uri) else { return };
    let twice = normalize_root_uri(&once)
        .unwrap_or_else(|e| panic!("normalized root {once:?} (from {uri:?}) is refused: {e}"));
    assert_eq!(twice, once, "normalize_root_uri is not idempotent on {uri:?}");
    // A joined child stays under the root it was joined to.
    let child = join_uri(&once, "_manifest/x");
    assert!(
        child.starts_with(once.trim_end_matches('/')),
        "join_uri({once:?}, ..) = {child:?} leaves the root"
    );
}
