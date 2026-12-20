#!/usr/bin/env python3
"""Every production reqwest builder goes through `fuigo_extra_ca::proxy_gate!` (W-NET-04).

Source check: a reqwest client constructor outside test code (`Client::builder`, `Client::new`, `Client::default`,
`ClientBuilder::new`, `ClientBuilder::default`, `reqwest::get`, under any name a `use` or `type` gives it) must be the direct
argument of `proxy_gate!(..)`, or be in ACCEPTED with the reason it must not use the OS proxy. A name that only the type
checker knows (`<Client as Default>::default()`, a re-export from another module) is left to clippy.toml's ban. A client's
own `.proxy(..)` must follow `.no_proxy()`, or an OS proxy added first would win.

Graph check (`--graph`, needs cargo): hyper-util's `client-proxy-system` must stay off in the shipped binary. With it every
client, ours or not, uses the OS proxy without the user opting in.
"""
import os
import re
import subprocess
import sys
import tempfile

# path -> (number of sites, reason)
ACCEPTED = {
    "crates/codegen/fuigo-workspace-daemon/src/preview_supervisor.rs": (2, "localhost preview server"),
    "crates/codegen/ptyctl-cli/src/registry.rs": (1, "localhost pty daemon"),
    "crates/codegen/fuigo-shell/build.rs": (1, "build script"),
    "crates/codegen/fuigo-tools/build.rs": (2, "build script"),
    "crates/common/fuigo-tracing/src/http_client.rs": (1, "`traced_client_new`; no production caller"),
    "crates/common/fuigo-computer-hub-sdk/src/oidc_provider.rs": (1, "fallback only; Fuigo injects its own client"),
}
# Comments, strings and char literals. A block comment nests, so `strip` finds its end itself.
TOKEN = re.compile(r"""//[^\n]*|/\*|\b[bc]?r(#*)".*?"\1|"(?:\\.|[^"\\])*"|'(?:\\[^\n]+?|[^\\'\n])'""", re.S)
PATH = re.compile(r"(?<![\w:])(?:::\s*)?((?:\w+\s*::\s*)+\w+)")
OWN_PROXY = re.compile(r"(\.no_proxy\(\)\s*)?\.proxy\(\s*(?=\S)(?!\))")
TEST_FILE = re.compile(r"(^|/)((tests|benches|examples|fuigo-test-support)/|(\w+_)?tests?\.rs$)")
# A test module, or a cfg(test) item at column 0, ends at the next column-0 brace.
TEST_ITEM = re.compile(r"^#\[cfg\((?:all\()?test\b[^\n]*\n(?:#\[[^\n]*\n|#\[allow\(\n(?:[^\n]*\n)*?\)\]\n)*[^\n;]*\{\n.*?^\}", re.M | re.S)


def blank(match):
    return re.sub(r"[^\n]", " ", match.group(0))


def strip(text):
    """`text` with comments and literals blanked; offsets and line numbers stay."""
    out, at = [], 0
    while m := TOKEN.search(text, at):
        end = m.end()
        if m.group(0) == "/*":
            depth = 1
            while depth and (mark := re.compile(r"/\*|\*/").search(text, end)):
                depth += 1 if mark.group(0) == "/*" else -1
                end = mark.end()
            if depth:
                end = len(text)
        out += text[at : m.start()], re.sub(r"[^\n]", " ", text[m.start() : end])
        at = end
    return "".join(out) + text[at:]


def constructors(text):
    """Offsets of reqwest client constructors in stripped text, under the names this file gives them."""
    crates = {"reqwest", "reqwest13"}
    clients, builders, gets = set(), set(), []
    crates |= set(re.findall(r"\b(?:use|extern\s+crate)\s+(?:::\s*)?reqwest(?:13)?\s+as\s+(\w+)\s*;", text))
    use = re.compile(r"\buse\s+(?:::\s*)?(?:%s)\s*::[^;]*;|\btype\s+\w+\s*=\s*(?:::\s*)?(?:%s)\s*::[^;]*;" % (("|".join(crates),) * 2))
    for item in use.finditer(text):
        if alias := re.match(r"type\s+(\w+)\s*=(?:\s*\w*\s*::)*\s*(Client|ClientBuilder)\s*;", item.group(0)):
            (clients if alias.group(2) == "Client" else builders).add(alias.group(1))
            continue
        names = {name: new or name for name, new in re.findall(r"\b(\w+)\b(?:\s+as\s+(\w+))?", item.group(0))}
        glob = "*" in item.group(0)
        clients |= {names[n] for n in ("Client",) if n in names} | ({"Client"} if glob else set())
        builders |= {names[n] for n in ("ClientBuilder",) if n in names} | ({"ClientBuilder"} if glob else set())
        crates |= {names[n] for n in ("self", "blocking") if n in names}
        if "get" in names:
            gets.append(item.span())
    sites = []
    for m in PATH.finditer(text):
        *outer, kind, last = re.split(r"\s*::\s*", m.group(1))
        root = outer[:-1] if outer[1:] and outer[-1] == "blocking" else outer
        ours = bool(root) and root[-1] in crates
        is_client = ours and kind == "Client" or not outer and kind in clients
        is_builder = ours and kind == "ClientBuilder" or not outer and kind in builders
        if (
            (is_client or is_builder) and last in ("builder", "new", "default")
            # Under any path when called without arguments; `reqwest_middleware::ClientBuilder::new(client)` takes a built client.
            or (kind, last) in (("Client", "builder"), ("ClientBuilder", "new"), ("ClientBuilder", "default"))
            and re.match(r"\s*\(\s*\)", text[m.end() : m.end() + 200])
            or last == "get" and (kind in crates or kind == "blocking" and outer and outer[-1] in crates)
        ):
            sites.append(m.start())
    # An import that names `get` by its path is already in `sites`.
    return sites + [a for a, b in gets if not any(a <= at < b for at in sites)]


def scan(path, text):
    """(ungated constructor lines, own-proxy-without-no_proxy lines) in production code."""
    if "reqwest" not in text or TEST_FILE.search(path):
        return [], []
    text = TEST_ITEM.sub(blank, strip(text))
    line = lambda at: text.count("\n", 0, at) + 1
    builders = [line(at) for at in constructors(text) if not text[:at].rstrip().endswith("proxy_gate!(")]
    proxies = [line(m.start()) for m in OWN_PROXY.finditer(text) if not m.group(1)]
    return sorted(builders), proxies


def check_sources(files):
    errors, accepted = [], {}
    for path, text in files:
        builders, proxies = scan(path, text)
        if path in ACCEPTED:
            accepted[path] = len(builders)
        else:
            errors += [f"{path}:{n}: reqwest builder without fuigo_extra_ca::proxy_gate!" for n in builders]
        if path != "crates/codegen/fuigo-extra-ca/src/system_proxy.rs":
            errors += [f"{path}:{n}: `.proxy(..)` without `.no_proxy()` first" for n in proxies]
    for path, (count, reason) in ACCEPTED.items():
        if accepted.get(path, 0) != count:
            errors.append(f"{path}: {accepted.get(path, 0)} ungated builder(s), {count} accepted ({reason})")
    return errors


def selftest():
    bad = "use reqwest::Client;\nfn a() {\n    Client::builder().build();\n}\n"
    good = "fn a() {\n    fuigo_extra_ca::proxy_gate!(reqwest::Client::builder()).build();\n}\n"
    test = "use reqwest::Client;\n#[cfg(test)]\nmod tests {\n    fn a() {\n        Client::builder();\n    }\n}\n"
    own = "fn a(b: reqwest::ClientBuilder) {\n    b.proxy(p);\n}\n"
    assert scan("x.rs", bad) == ([3], [])
    assert scan("x.rs", "fn a() {\n    ::reqwest::Client::builder().build();\n}\n") == ([2], [])
    assert scan("x.rs", "fn a() {\n    (reqwest::Client::new(), reqwest::Client::new());\n}\n") == ([2, 2], [])
    assert scan("x.rs", good) == ([], [])
    assert scan("x.rs", test) == ([], [])
    assert scan("x.rs", test + bad) == ([10], [])
    assert scan("x.rs", own) == ([], [2])
    assert scan("x.rs", own.replace("b.proxy", "b.no_proxy().proxy")) == ([], [])
    # R-194: every spelling of a constructor, and its gated twin.
    for uses, call in [
        ("use reqwest::Client;", "Client::new()"),
        ("use reqwest::{Client, Url};", "Client::default()"),
        ("use reqwest::Client as Http;", "Http::new()"),
        ("use reqwest::{\n    blocking::Client as Http,\n};", "Http::builder()"),
        ("use reqwest::ClientBuilder as B;", "B::new()"),
        ("use reqwest as rq;", "rq::Client::new()"),
        ("use reqwest13 as rq;", "rq::blocking::Client::new()"),
        ("use reqwest::{self as rq};", "rq::Client::new()"),
        ("use reqwest::blocking;", "blocking::Client::new()"),
        ("use reqwest::*;", "Client::new()"),
        ("type Http = reqwest::Client;", "Http::new()"),
        ("", "reqwest::Client::new()"),
        ("", "Some(1).map_or_else(reqwest::Client::new, f)"),
        ("", "reqwest::get(url)"),
        ("", "reqwest::blocking::get(url)"),
        ("", "reqwest::Client\n        ::builder(\n        )"),
        ("", "let u = \"https://h\"; reqwest::Client::new()"),
        ("", "let u = r#\"a\"//\"#; let c = '\"'; reqwest::Client::new()"),
        ("", "/* a /* b */ c */ reqwest::Client::new()"),
    ]:
        source = f"{uses}\nfn a() {{\n    {call};\n}}\n// reqwest\n"
        assert len(scan("x.rs", source)[0]) == 1, source
        for name in ("latest.rs", "contest.rs", "src/attests.rs"):
            assert scan(name, source)[0], name
        for name in ("tests.rs", "a/x_test.rs", "a/x_tests.rs", "a/tests/x.rs"):
            assert not scan(name, source)[0], name
    assert scan("x.rs", "use reqwest::get;\n") == ([1], [])
    assert scan("x.rs", "use reqwest13 as reqwest;\nfn a() {\n    proxy_gate!(\n        reqwest::Client::new()\n    );\n}\n") == ([], [])
    for other in (
        "use reqwest::Url;\nfn a() {\n    reqwest_middleware::ClientBuilder::new(client);\n    hub::Client::new();\n    map.get(1);\n}\n",
        "use reqwest_middleware as middleware;\nfn a() {\n    middleware::ClientBuilder::new(client);\n}\n",
        "fn a() {\n    let s = \"reqwest::Client::new()\";\n    // reqwest::get(x)\n    /* reqwest::Client::new() */\n}\n",
    ):
        assert scan("x.rs", other) == ([], []), other
    # `*` in a git pathspec crosses `/`: a builder deep in a crate is listed and caught.
    with tempfile.TemporaryDirectory() as root:
        deep = "crates/a/b/src/deep/er/x.rs"
        os.makedirs(os.path.dirname(os.path.join(root, deep)))
        with open(os.path.join(root, deep), "w", encoding="utf-8") as out:
            out.write(bad)
        subprocess.run(["git", "init", "-q", root], check=True)
        subprocess.run(["git", "-C", root, "add", "."], check=True)
        assert tracked(root) == [deep]
        assert any(deep in error for error in check_sources([(deep, bad)]))
    assert len(check_sources([("x.rs", bad + own)])) == 2 + len(ACCEPTED)
    assert graph_error("hyper-util v0.1.20\n└── hyper-util feature \"client-proxy-system\"\n")
    assert not graph_error("hyper-util v0.1.20\n└── hyper-util feature \"client-proxy\"\n")
    assert graph_error("")


def graph_error(tree):
    if "hyper-util v" not in tree:
        return "cargo tree did not show hyper-util; the graph check proves nothing"
    if '"client-proxy-system"' in tree:
        return "hyper-util `client-proxy-system` is on (reqwest `system-proxy`): every client would use the OS proxy"
    return None


def tracked(root="."):
    return subprocess.run(["git", "-C", root, "ls-files", "crates/*.rs"], capture_output=True, text=True, check=True).stdout.split()


def main():
    selftest()
    if "--selftest" in sys.argv:
        return 0
    errors = check_sources((name, open(name, encoding="utf-8").read()) for name in tracked())
    if "--graph" in sys.argv:
        tree = subprocess.run(
            ["cargo", "tree", "--locked", "-p", "fuigo-pager-bin", "-e", "normal,features", "--target", "all", "-i", "hyper-util"],
            capture_output=True, text=True, check=True,
        ).stdout
        errors += filter(None, [graph_error(tree)])
    print("\n".join(errors) or "proxy gate: ok")
    return bool(errors)


if __name__ == "__main__":
    sys.exit(main())
