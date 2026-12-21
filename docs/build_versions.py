#!/usr/bin/env python3
"""Build the docs for main and every release tag into one versioned site.

Each version lands in `site/<tag>/` and main in `site/main/`; `site/latest/`
holds the newest release. Every version shows the landing page and the
benchmarks and design pages from main.
`versions.json` feeds the theme's version selector in
the format mike writes. The root, and any link from before the site had
versions, redirects to `latest/`, which every version names as the canonical
copy of a page it shares.

Run from anywhere: `python3 docs/build_versions.py [OUT]` writes to
`docs/site` unless given another folder, and `--serve [PORT]` previews the
site on port 8000 from a temporary folder. It needs the release tags, so CI
checks out the full history. For writing docs, `zensical serve` reloads on
every edit but has no version selector.

GitHub Pages controls cache headers and can serve cached content for 10 minutes.
Immediate freshness requires host/CDN revalidation for mutable pages and assets.
"""

import argparse
import functools
import http.server
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

DOCS = Path(__file__).resolve().parent
REPO = DOCS.parent
SITE = DOCS / "site"
URL = "https://smeltagent.dev/"
# The first release whose docs the selector offers.
FIRST = (0, 6, 0)
# What a docs build reads from a checkout.
TREES = ("docs", "runtime")
SELECTOR_CSS = "stylesheets/versions.css"
# Guide pages that describe smelt today, not one release, with their nav titles.
# Every build takes them from main, so an old version never shows stale numbers.
SITE_PAGES = {
    "docs/guide/benchmarks.md": "Benchmarks",
    "docs/guide/design.md": "Why smelt",
}
# The landing page and the site pages, relative to `docs/`. They belong to the
# site, not to any one version, so every build takes them from main, with their
# templates and the logos and replays the landing page embeds.
HOME = (
    "overrides/home.html",
    "docs/index.md",
    "overrides/benchmarks.html",
    "overrides/partials/charts.html",
    "docs/javascripts/home.js",
    "docs/assets/social-card.png",
    *SITE_PAGES,
    *(
        path.relative_to(DOCS).as_posix()
        for folder in ("overrides/.icons/agent", "overrides/.icons/brand", "docs/assets/integrations")
        for path in sorted((DOCS / folder).iterdir())
    ),
)
# Files fetched at the site root by tools that don't run the 404 redirect,
# like `curl | sh` and LLM crawlers, taken from main.
ROOT = ("install.sh", "llms.txt")


def git(*args: str) -> bytes:
    return subprocess.run(["git", *args], cwd=REPO, check=True, capture_output=True).stdout


def release_tags() -> list[str]:
    """Release tags from `FIRST` on, newest first; prereleases have no docs of their own."""
    tags = git("tag", "--list", "v*", "--sort=-v:refname").decode().split()
    return [
        tag
        for tag in tags
        if re.fullmatch(r"v\d+\.\d+\.\d+", tag)
        and tuple(int(part) for part in tag[1:].split(".")) >= FIRST
    ]


def home_files() -> list[str]:
    """`HOME` and the replays the landing page plays."""
    replays = {
        replay
        for page in HOME[:2]
        for replay in re.findall(r'data-replay="(assets/replays/[^"]+)"', (DOCS / page).read_text())
    }
    return [*HOME, *(f"docs/{replay}" for replay in sorted(replays))]


def add_site_pages(config: str) -> str:
    """Add the nav entry of each site page that this version's config lacks,
    after its last guide page."""
    for page, title in SITE_PAGES.items():
        nav = page.removeprefix("docs/")
        if f'"{nav}"' in config:
            continue
        entries = list(re.finditer(r'^( *)\{ "[^"]+" = "guide/[^"]+\.md" \},?\n', config, flags=re.MULTILINE))
        if not entries:
            continue
        last = entries[-1]
        line = last[0].rstrip("\n").removesuffix(",") + ",\n"
        entry = f'{last[1]}{{ "{title}" = "{nav}" }},\n'
        config = config[: last.start()] + line + entry + config[last.end() :]
    return config


def link_missing_pages_to_main(docs: Path) -> None:
    """Point links on the site pages at main's docs where this version lacks the page."""
    root = (docs / "docs").resolve()
    for page in (path for path in HOME if path.endswith(".md")):
        file = docs / page

        def replace(match: re.Match[str], file: Path = file) -> str:
            target = (file.parent / match[2]).resolve()
            if target.is_file():
                return match[0]
            url = target.relative_to(root).as_posix().removesuffix("index.md").removesuffix(".md")
            url = url if not url or url.endswith("/") else url + "/"
            return f"{match[1]}({URL}main/{url}{match[3] or ''})"

        text = file.read_text()
        linked = re.sub(r"(\[[^\]]*\])\(([^)#\s:]+\.md)(#[^)\s]*)?\)", replace, text)
        if linked != text:
            file.write_text(linked)


def normalize_replay_paths(site: Path) -> None:
    """Keep local replay URLs within this version, including in old releases."""
    for page in site.rglob("*.html"):

        def replace(match: re.Match[str], page: Path = page) -> str:
            asset = site / match[1]
            if not asset.is_file():
                raise FileNotFoundError(f"{page}: missing replay {match[1]}")
            relative = Path(os.path.relpath(asset, page.parent)).as_posix()
            return f'data-replay="{relative}"'

        text = page.read_text()
        normalized = re.sub(r'data-replay="(?:\./|\.\./)*(assets/replays/[^"?#]+)"', replace, text)
        if normalized != text:
            page.write_text(normalized)


def build(source: Path, name: str, strict: bool) -> bool:
    """Build the docs tree at `source` into `site/<name>/`."""
    config = source / "zensical.toml"
    text = re.sub(r"^site_url = .*$", f'site_url = "{URL}{name}/"', config.read_text(), count=1, flags=re.MULTILINE)
    # Archived releases also use full-page navigation, not their old client-side router.
    text = re.sub(r'^\s*"navigation\.instant(?:\.[^"]+)?",?\n', "", text, flags=re.MULTILINE)
    # The selector belongs to the versioned site, not to any one version, so
    # every build gets it here and `zensical serve` goes without.
    text += '\n[project.extra.version]\nprovider = "mike"\n'
    text = re.sub(r"^extra_css = \[", f'extra_css = ["{SELECTOR_CSS}", ', text, count=1, flags=re.MULTILINE)
    text = add_site_pages(text)
    shutil.copy(DOCS / "versions.css", source / "docs" / SELECTOR_CSS)
    for path in home_files():
        (source / path).parent.mkdir(parents=True, exist_ok=True)
        shutil.copy(DOCS / path, source / path)
    link_missing_pages_to_main(source)
    config.write_text(text)
    command = ["zensical", "build", "--strict"] if strict else ["zensical", "build"]
    if subprocess.run(command, cwd=source, check=False).returncode != 0:
        print(f"warning: the docs for {name} did not build, leaving them out", file=sys.stderr)
        return False
    normalize_replay_paths(source / "site")
    shutil.copytree(source / "site", SITE / name)
    return True


def checkout(ref: str | None, into: Path) -> Path:
    """The docs of `ref`, or of the working tree when `ref` is None, with the
    runtime they take snippets from."""
    if ref is None:
        for tree in TREES:
            shutil.copytree(REPO / tree, into / tree, ignore=shutil.ignore_patterns("site"))
    else:
        with tarfile.open(fileobj=io.BytesIO(git("archive", ref, *TREES))) as archive:
            archive.extractall(into, filter="data")
    return into / "docs"


def redirect(to: str) -> str:
    """A page that sends browsers and crawlers to the site path `to`."""
    return (
        '<!doctype html><meta charset="utf-8"><title>smelt docs</title>'
        f'<link rel="canonical" href="{URL}{to.lstrip("/")}">'
        f'<meta http-equiv="refresh" content="0; url={to}">'
        f'<script>location.replace("{to}" + location.search + location.hash)</script>'
    )


def pages(version: Path) -> list[str]:
    """The URL path of every page in a built version, relative to it."""
    return sorted(
        page.relative_to(version).as_posix().removesuffix("index.html")
        for page in version.rglob("index.html")
    )


def point_canonicals_at(site: Path, home: str) -> None:
    """Name `home`'s copy of a page as the canonical address of every version's
    copy, so search engines index one copy instead of one per release."""
    shared = set(pages(site / home))
    for version in (path for path in site.iterdir() if path.is_dir() and path.name != home):
        for path in shared & set(pages(version)):
            page = version / path / "index.html"
            text = page.read_text()
            pointed, found = re.subn(
                r'<link rel="canonical" href="[^"]*">',
                f'<link rel="canonical" href="{URL}{home}/{path}">',
                text,
                count=1,
            )
            if not found:
                raise ValueError(f"{page}: no canonical link")
            if pointed != text:
                page.write_text(pointed)


def redirect_unversioned(site: Path, home: str) -> None:
    """Redirect each page's address from before the site had versions to its
    copy in `home`, so old links and search results keep working."""
    for path in pages(site / home):
        if path and not (site / path).exists():
            (site / path).mkdir(parents=True)
            (site / path / "index.html").write_text(redirect(f"/{home}/{path}"))


def main() -> None:
    if SITE.exists():
        shutil.rmtree(SITE)
    SITE.mkdir()
    tags = release_tags()
    sys.path.insert(0, str(REPO / "scripts"))
    import changelog

    # A release tag exists while the installers are still building. Only
    # advertise published releases on Pages; local previews use local tags.
    published = os.environ.get("SMELT_PUBLISHED_TAGS")
    feed_tags = Path(published).read_text().splitlines() if published else tags
    changelog.publish_feed(SITE, feed_tags, preview=not published)
    versions = []
    with tempfile.TemporaryDirectory() as tmp:
        if not build(checkout(None, Path(tmp) / "main"), "main", strict=True):
            sys.exit("the docs on main must build")
        for name in ROOT:
            shutil.copy(SITE / "main" / name, SITE / name)
        versions.append({"version": "main", "title": "main (unreleased)", "aliases": []})
        latest = None
        for tag in tags:
            # The newest release is built as `latest`, so its pages name that
            # as their canonical address, and copied to its tag.
            name = "latest" if latest is None else tag
            if not build(checkout(tag, Path(tmp) / tag), name, strict=False):
                continue
            if latest is None:
                latest = tag
                shutil.copytree(SITE / "latest", SITE / tag)
            versions.append(
                {"version": tag, "title": tag, "aliases": ["latest"] if tag == latest else []}
            )
    (SITE / "versions.json").write_text(json.dumps(versions, indent=2) + "\n")

    home = "latest" if latest else "main"
    (SITE / "index.html").write_text(redirect(f"/{home}/"))
    point_canonicals_at(SITE, home)
    redirect_unversioned(SITE, home)
    (SITE / "robots.txt").write_text(f"User-agent: *\nAllow: /\n\nSitemap: {URL}{home}/sitemap.xml\n")
    (SITE / "404.html").write_text(
        '<!doctype html><meta charset="utf-8"><title>Page not found</title>'
        f'<p>Page not found. <a href="/{home}/">Go to the docs</a>.</p>'
    )
    print(f"built {', '.join(v['version'] for v in versions)} into {SITE}")


def serve(port: int) -> None:
    handler = functools.partial(http.server.SimpleHTTPRequestHandler, directory=SITE)
    with http.server.ThreadingHTTPServer(("0.0.0.0", port), handler) as server:
        print(f"serving the versioned docs on http://localhost:{port}/")
        server.serve_forever()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description="Build the docs for main and every release.")
    parser.add_argument("out", nargs="?", type=Path, help="where to write the site (default docs/site)")
    parser.add_argument(
        "--serve", type=int, nargs="?", const=8000, metavar="PORT", help="then serve it (default port 8000)"
    )
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as preview:
        # A preview stays out of docs/site, which `zensical serve` owns.
        SITE = (args.out or (Path(preview) / "site" if args.serve else SITE)).resolve()
        main()
        if args.serve:
            try:
                serve(args.serve)
            except KeyboardInterrupt:
                pass
