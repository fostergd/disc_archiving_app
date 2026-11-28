"""Counts-only, nonexecuting x64 instruction evidence for binary email-shaped matches."""
import argparse
from collections import Counter
import hashlib
import io
import json
from pathlib import Path
import re
import runpy
import struct
import subprocess
import tempfile
import unittest
import urllib.error
import zipfile

ROOT = Path(__file__).resolve().parents[1]
AUDIT = runpy.run_path(str(ROOT / "scripts/audit-legacy-preview.py"))
MAX_BINARY = 64 * 1024 * 1024
MAX_FUNCTION = 256 * 1024
LINE = re.compile(r"^\s*([0-9a-fA-F]+):[ \t]+((?:[0-9a-fA-F]{2}[ \t]+)+)(\S.*)$")
UNKNOWN = re.compile(r"^(?:<unknown>|\.|db\b|invalid\b)", re.I)


def pe_layout(raw):
    # Existing scanner independently checks PE raw ranges and architecture.
    AUDIT["pe_section_context"](raw)
    pe = struct.unpack_from("<I", raw, 60)[0]
    count = struct.unpack_from("<H", raw, pe+6)[0]
    size = struct.unpack_from("<H", raw, pe+20)[0]
    opt = pe+24
    if size < 144 or struct.unpack_from("<H", raw, opt)[0] != 0x20b:
        raise ValueError("expected x64 PE32+ optional header")
    base = struct.unpack_from("<Q", raw, opt+24)[0]
    if struct.unpack_from("<I", raw, opt+108)[0] < 4:
        raise ValueError("missing PE exception directory")
    sections = []
    for i in range(count):
        off = opt+size+40*i
        virtual_size, rva, raw_size, pointer = struct.unpack_from("<IIII", raw, off+8)
        flags = struct.unpack_from("<I", raw, off+36)[0]
        if raw_size:
            sections.append((rva, min(raw_size, virtual_size or raw_size), pointer,
                             bool(flags & 0x20000000)))
    def map_rva(rva, length, executable=False):
        candidates = [ptr+rva-start for start,n,ptr,code in sections
                      if start <= rva and rva+length <= start+n and (code or not executable)]
        if len(candidates) != 1:
            raise ValueError("ambiguous or unmapped PE range")
        return candidates[0]
    table_rva, table_size = struct.unpack_from("<II", raw, opt+112+3*8)
    if not table_size or table_size % 12 or table_size > 8*1024*1024:
        raise ValueError("invalid exception table")
    table = map_rva(table_rva, table_size)
    functions = []
    for i in range(table, table+table_size, 12):
        start,end,unwind = struct.unpack_from("<III", raw, i)
        if not (start or end or unwind):
            continue
        if start >= end or not unwind:
            raise ValueError("invalid runtime function range")
        functions.append((start,end))
    return base,sections,functions,map_rva


def classify_instructions(output, function_bytes, function_va, match_start, match_end):
    # Only accept a continuous stream from the independently mapped function
    # start. Verify every displayed instruction byte against the executable.
    cursor = function_va
    interior = 0
    for line in output.splitlines():
        match = LINE.match(line)
        if not match:
            continue
        address = int(match.group(1),16)
        if address < function_va:
            continue
        if address != cursor or UNKNOWN.match(match.group(3)):
            return "unresolved_disassembly"
        data = bytes.fromhex(match.group(2))
        offset = address-function_va
        if not 1 <= len(data) <= 15 or function_bytes[offset:offset+len(data)] != data:
            return "unresolved_disassembly"
        if match_start < address < match_end:
            interior += 1
        cursor += len(data)
        if cursor >= match_end:
            return ("crosses_verified_instruction_boundary" if interior
                    else "within_single_instruction_unresolved")
    return "unresolved_disassembly"


def classify_binary(path, objdump):
    if path.stat().st_size > MAX_BINARY:
        raise ValueError("binary exceeds review bound")
    raw = path.read_bytes()
    count = AUDIT["scan"](raw)["email"]
    byte_matches = list(AUDIT["PATTERNS"]["email"].finditer(raw))
    if count < len(byte_matches):
        raise ValueError("email occurrence count mismatch")
    counts = Counter()
    if count > len(byte_matches):
        counts["non_byte_encoding_unresolved"] = count-len(byte_matches)
    base,sections,functions,map_rva = pe_layout(raw)
    for match in byte_matches:
        start,end = match.span()
        locations = [rva+start-ptr for rva,size,ptr,code in sections
                     if code and ptr <= start and end <= ptr+size]
        if len(locations) != 1:
            counts["outside_unique_executable_range"] += 1
            continue
        rva = locations[0]
        candidates = [(lo,hi) for lo,hi in functions if lo <= rva and rva+end-start <= hi]
        if len(candidates) != 1:
            counts["outside_unique_unwind_function"] += 1
            continue
        lo,hi = candidates[0]
        if hi-lo > MAX_FUNCTION:
            counts["function_exceeds_review_bound"] += 1
            continue
        offset = map_rva(lo,hi-lo,executable=True)
        # The disassembler is a trusted pinned tool. It reads, never executes,
        # the input binary. Neither its raw output nor any match is logged.
        try:
            result = subprocess.run([str(objdump),"--disassemble","--x86-asm-syntax=intel",
                                     "--start-address="+hex(base+lo),"--stop-address="+hex(base+hi),
                                     str(path)], stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                    encoding="utf-8", errors="replace", timeout=45)
        except (OSError,subprocess.TimeoutExpired):
            counts["disassembler_unavailable"] += 1
            continue
        if result.returncode or len(result.stdout)>8*1024*1024:
            counts["disassembler_unavailable"] += 1
            continue
        counts[classify_instructions(result.stdout,raw[offset:offset+hi-lo],base+lo,
                                     base+rva,base+rva+end-start)] += 1
    if sum(counts.values()) != count:
        raise ValueError("instruction review count mismatch")
    return {"name":path.name,"sha256":hashlib.sha256(raw).hexdigest(),
            "occurrences":count,"instruction_evidence":dict(sorted(counts.items()))}


def inspect(directory, objdump, include_legacy, output=None):
    names = ("disc-archive.exe","disc-archive-studio.exe")
    report = {"scope":"x64 exception-table function mapping and independently byte-verified linear instruction decoding; evidence only, not automatic clearance",
              "distribution_approved":False,"current":[classify_binary(directory/n,objdump) for n in names],
              "legacy_status":"not_requested","legacy":[]}
    if include_legacy:
        try:
            raw = AUDIT["download"](AUDIT["ZIP"])
            sidecar = AUDIT["download"](AUDIT["SIDECAR"])
        except (urllib.error.URLError,TimeoutError):
            report["legacy_status"] = "unavailable"
        else:
            if sidecar.decode("ascii").strip() != hashlib.sha256(raw).hexdigest()+"  "+AUDIT["ZIP"]:
                raise ValueError("legacy sidecar mismatch")
            AUDIT["inspect_zip"](raw)
            with tempfile.TemporaryDirectory() as tmp, zipfile.ZipFile(io.BytesIO(raw)) as z:
                for name in names:
                    path = Path(tmp)/name
                    path.write_bytes(z.read(name))
                    report["legacy"].append(classify_binary(path,objdump))
            report["legacy_status"] = "inspected"
    if output is not None:
        with output.open("x",encoding="utf-8") as stream:
            json.dump(report,stream,sort_keys=True)
    print("BINARY_INSTRUCTION_EVIDENCE "+json.dumps(report,sort_keys=True,separators=(",",":")))


class Tests(unittest.TestCase):
    def test_verified_boundaries(self):
        raw = bytes.fromhex("48 83 ec 28 90 48 83 c4 28 c3")
        lines = "140001000: 48 83 ec 28  sub rsp, 40\n140001004: 90  nop\n140001005: 48 83 c4 28  add rsp, 40\n140001009: c3  ret\n"
        base = 0x140001000
        self.assertEqual(classify_instructions(lines,raw,base,base+2,base+7),
                         "crosses_verified_instruction_boundary")
        self.assertEqual(classify_instructions(lines,raw,base,base+1,base+3),
                         "within_single_instruction_unresolved")
        self.assertEqual(classify_instructions(lines.replace("90  nop","91  nop"),raw,base,base+2,base+7),
                         "unresolved_disassembly")
        self.assertEqual(classify_instructions(lines.replace("90  nop","90  <unknown>"),raw,base,base+2,base+7),
                         "unresolved_disassembly")
        self.assertEqual(classify_instructions(lines.splitlines()[1],raw,base,base+2,base+7),
                         "unresolved_disassembly")

    def test_pe_layout(self):
        raw = bytearray(1536)
        raw[:2] = b"MZ"
        struct.pack_into("<I",raw,60,64)
        raw[64:68] = b"PE\0\0"
        struct.pack_into("<HH",raw,68,0x8664,2)
        struct.pack_into("<H",raw,84,240)
        opt = 88
        struct.pack_into("<H",raw,opt,0x20b)
        struct.pack_into("<Q",raw,opt+24,0x140000000)
        struct.pack_into("<I",raw,opt+108,16)
        struct.pack_into("<II",raw,opt+112+3*8,0x2000,12)
        section = opt+240
        struct.pack_into("<IIII",raw,section+8,512,0x1000,512,512)
        struct.pack_into("<I",raw,section+36,0x60000020)
        struct.pack_into("<IIII",raw,section+40+8,512,0x2000,512,1024)
        struct.pack_into("<I",raw,section+40+36,0x40000040)
        struct.pack_into("<III",raw,1024,0x1010,0x1020,0x2020)
        base,sections,functions,mapping = pe_layout(bytes(raw))
        self.assertEqual(base,0x140000000)
        self.assertEqual(functions,[(0x1010,0x1020)])
        self.assertEqual(mapping(0x1010,16,True),528)
        with self.assertRaises(ValueError):
            mapping(0x2000,12,True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test",action="store_true")
    parser.add_argument("--current-release-directory",type=Path)
    parser.add_argument("--objdump",type=Path)
    parser.add_argument("--include-legacy",action="store_true")
    parser.add_argument("--output",type=Path)
    args = parser.parse_args()
    if args.self_test:
        if not unittest.TextTestRunner(verbosity=2).run(unittest.defaultTestLoader.loadTestsFromTestCase(Tests)).wasSuccessful():
            raise SystemExit(1)
    elif args.current_release_directory and args.objdump:
        try:
            inspect(args.current_release_directory,args.objdump,args.include_legacy,args.output)
        except (ValueError,OSError,struct.error,zipfile.BadZipFile):
            print("BINARY_INSTRUCTION_EVIDENCE_INCOMPLETE: review required")
            raise SystemExit(1) from None
    else:
        parser.error("specify --self-test or executable directory and objdump")
