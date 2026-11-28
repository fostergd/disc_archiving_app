"""Preserve leading and non-leading source-level legal notices from pinned Apache-scope candidates."""
import base64
import hashlib
import json
from pathlib import Path
import re
import subprocess

ROOT = Path(__file__).resolve().parents[1]
LIMIT = 65536
FULL_FILE_LIMIT = 16*1024*1024
FULL_PACKAGE_LIMIT = 256*1024*1024
SOURCE_SUFFIXES = {".rs", ".c", ".h", ".cc", ".cpp", ".hpp", ".inl", ".idl", ".s", ".asm"}
COMMENT = re.compile(rb"\s*(/\*.*?\*/|(?://[^\n]*(?:\n|$))+)", re.S)
LEGAL = re.compile(rb"copyright|SPDX-License-Identifier|licensed under|license, version|permission is hereby granted|redistribution and use|public\s+domain|without warranty", re.I)


def digest(raw):
    return hashlib.sha256(raw).hexdigest()


def header_blocks(raw):
    # Preserve exact source-comment bytes, including CRLF. Do not copy code.
    # This is a leading-comment scan, not a complete source/header audit.
    data = raw[:LIMIT]
    offset = 3 if data.startswith(b"\xef\xbb\xbf") else 0
    out = []
    while True:
        match = COMMENT.match(data, offset)
        if not match:
            break
        block = match.group(1)
        if LEGAL.search(block):
            out.append(block)
        offset = match.end()
    tail = data[offset:].lstrip()
    incomplete = len(raw) > LIMIT and (not tail or tail.startswith((b"/*", b"//")))
    return out, incomplete


# Whole-file pass for line-start comments (including indentation and
# contiguous line-comment groups). Deliberately not a language lexer; avoid
# pretending that strings, macros, or arbitrary inline comments are parsed.
FULL_COMMENT = re.compile(rb"^[ \t]*(/\*[\s\S]*?\*/|//[^\r\n]*(?:\r\n|\n|$)(?:[ \t]*//[^\r\n]*(?:\r\n|\n|$))*)", re.M)


def source_blocks(raw):
    leading, truncated = header_blocks(raw)
    scan = raw[3:] if raw.startswith(b"\xef\xbb\xbf") else raw
    full = [m.group(1) for m in FULL_COMMENT.finditer(scan) if LEGAL.search(m.group(1))]
    # Preserve the original leading scanner's exact blocks as well.
    return list(dict.fromkeys(leading + full)), truncated, len(set(full)-set(leading))


def package_report(directory):
    directory = directory.resolve()
    rows = {}
    count = 0
    scanned = 0
    incomplete = 0
    full_scanned = 0
    nonleading = 0
    for path in sorted(directory.rglob("*")):
        if not path.is_file() or path.suffix.lower() not in SOURCE_SUFFIXES:
            continue
        if not path.resolve().is_relative_to(directory):
            raise ValueError("source notice path escaped package")
        count += 1
        if count > 30000:
            raise ValueError("source notice file count exceeds bound")
        if path.stat().st_size > FULL_FILE_LIMIT:
            raise ValueError("full source notice file exceeds bound")
        with path.open("rb") as stream:
            raw = stream.read(FULL_FILE_LIMIT+1)
        if len(raw) > FULL_FILE_LIMIT:
            raise ValueError("full source notice file exceeds bound")
        full_scanned += len(raw)
        scanned += min(len(raw), LIMIT)
        if full_scanned > FULL_PACKAGE_LIMIT:
            raise ValueError("full source notice package exceeds bound")
        blocks, truncated, additional = source_blocks(raw)
        incomplete += int(truncated)
        nonleading += additional
        relative = path.relative_to(directory).as_posix()
        for block in blocks:
            key = digest(block)
            entry = rows.setdefault(key, {"sha256":key, "sources":set(), "text":None})
            entry["sources"].add(relative)
            # UTF-8 text is directly readable; base64 retains other encodings.
            try:
                entry["text"] = block.decode("utf-8")
                entry["encoding"] = "utf-8"
            except UnicodeDecodeError:
                entry["text"] = base64.b64encode(block).decode("ascii")
                entry["encoding"] = "base64"
    if count == 0:
        raise ValueError("no source files inspected for package")
    return {"source_files":count, "prefix_bytes_scanned":scanned,
            "full_source_bytes_scanned":full_scanned, "additional_full_scan_blocks":nonleading,
            "possibly_truncated_headers":incomplete,
            "notice_blocks":[{**row,"sources":sorted(row["sources"])}
                             for _,row in sorted(rows.items())]}


def report():
    inventory = json.loads((ROOT/"docs/compliance/windows-redistribution-index.json").read_text(encoding="utf-8"))
    lock = digest((ROOT/"Cargo.lock").read_bytes())
    if lock != inventory["lock_sha256"]:
        raise ValueError("source notice lock mismatch")
    expected = {p["package"]:p for p in inventory["packages"] if "Apache-2.0" in p["proposed_terms"]}
    if len(expected) != 12:
        raise ValueError("Apache source notice scope changed; review required")
    proc = subprocess.run(["cargo","metadata","--locked","--offline","--format-version","1",
                           "--filter-platform","x86_64-pc-windows-msvc","--features","gui"],
                          cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    if proc.returncode:
        raise ValueError("locked registry metadata unavailable")
    metadata = json.loads(proc.stdout)
    packages = {}
    for p in metadata["packages"]:
        key = p["name"]+"@"+p["version"]
        if key not in expected:
            continue
        if key in packages or not (p.get("source") or "").startswith("registry+"):
            raise ValueError("unexpected or duplicate source notice identity")
        if p["license"] != expected[key]["declared_license"]:
            raise ValueError("source notice declaration differs")
        manifest = Path(p["manifest_path"])
        if not manifest.is_file() or manifest.name != "Cargo.toml":
            raise ValueError("missing source manifest")
        packages[key] = package_report(manifest.parent)
    if set(packages) != set(expected):
        raise ValueError("source notice candidate coverage mismatch")
    return {"schema":1,"lock_sha256":lock,
            "scope":"Leading plus line-start C/Rust-style legal comments throughout selected source files from 12 pinned Apache-obligation candidates, up to 16 MiB per file and 256 MiB per package; not a language lexer or proof of exact linkage",
            "distribution_approved":False,"packages":packages}


def encode_report(value):
    return (json.dumps(value, sort_keys=True, indent=2, ensure_ascii=True)+"\n").encode("utf-8")


def summary(value):
    return {key:{"source_files":row["source_files"],"notice_blocks":len(row["notice_blocks"]),
                 "possibly_truncated_headers":row["possibly_truncated_headers"],
                 "prefix_bytes_scanned":row["prefix_bytes_scanned"],
                 "full_source_bytes_scanned":row["full_source_bytes_scanned"],
                 "additional_full_scan_blocks":row["additional_full_scan_blocks"]}
            for key,row in sorted(value["packages"].items())}
