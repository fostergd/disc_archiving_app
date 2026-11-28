"""Validate the exact candidate ZIP against inspected build evidence. Never publish."""
import argparse
import hashlib
import io
import json
from pathlib import Path
import re
import unittest
import zipfile

ROOT = Path(__file__).resolve().parents[1]
REPO = "fostergd/disc_archiving_app"
ZIP_NAME = "disc-archive-windows-x64-preview.zip"
PAYLOAD = {"disc-archive.exe", "disc-archive-studio.exe", "README.md",
           "WINDOWS_ACCEPTANCE.md", "LICENSE.md", "THIRD_PARTY_NOTICES.md",
           "THIRD_PARTY_LICENSES.zip"}
BINARIES = {"disc-archive.exe", "disc-archive-studio.exe"}
MAX_ZIP = 128*1024*1024
REQUIRED_BLOCKERS = {"legacy_release_disposition", "owner_release_authorization"}
REDISTRIBUTION_BLOCKER = "final_redistribution_review"
BINARY_BLOCKER = "binary_pattern_disposition"


def digest(raw):
    return hashlib.sha256(raw).hexdigest()


def read_zip(raw, limit):
    with zipfile.ZipFile(io.BytesIO(raw)) as archive:
        infos=archive.infolist()
        names=[i.filename for i in infos]
        if len(names)!=len({n.casefold() for n in names}) or len(names)>1000:
            raise ValueError("duplicate or excessive ZIP entries")
        if any(i.is_dir() or "\\" in i.filename or ":" in i.filename or
               any(part in ("",".","..") for part in i.filename.split("/"))
               for i in infos):
            raise ValueError("unsafe ZIP entry")
        if sum(i.file_size for i in infos)>limit:
            raise ValueError("expanded ZIP exceeds bound")
        return {i.filename:archive.read(i) for i in infos}


def verify_package(raw, sidecar, runtime, expected_docs, expected_notice_bundle):
    if sidecar.decode("ascii").strip()!=digest(raw)+"  "+ZIP_NAME:
        raise ValueError("external ZIP checksum mismatch")
    items=read_zip(raw,MAX_ZIP)
    if set(items)!=PAYLOAD|{"SHA256SUMS.txt"}:
        raise ValueError("candidate payload mismatch")
    checks=items["SHA256SUMS.txt"].decode("ascii").splitlines()
    expected={digest(items[name])+"  "+name for name in PAYLOAD}
    if len(checks)!=len(expected) or set(checks)!=expected:
        raise ValueError("candidate internal checksum mismatch")
    if runtime.get("distribution_approved") is not False:
        raise ValueError("unexpected runtime evidence approval")
    rows=runtime["binaries"]
    if len(rows)!=2 or {row["name"] for row in rows}!=BINARIES:
        raise ValueError("runtime evidence binary identity mismatch")
    for row in rows:
        data=items[row["name"]]
        if digest(data)!=row["sha256"] or len(data)!=row["size"] or row["machine"]!="x86_64":
            raise ValueError("candidate binary differs from inspected build")
    if set(expected_docs)!=PAYLOAD-BINARIES-{"THIRD_PARTY_LICENSES.zip"}:
        raise ValueError("expected document set mismatch")
    if any(items[n]!=data for n,data in expected_docs.items()):
        raise ValueError("candidate documents differ from source")
    if items["THIRD_PARTY_LICENSES.zip"] != expected_notice_bundle:
        raise ValueError("candidate notice bundle differs from validated archive")
    notices=read_zip(items["THIRD_PARTY_LICENSES.zip"],MAX_ZIP)
    manifest=json.loads(notices.pop("MANIFEST.json"))
    if manifest!={"schema":1,"lock_sha256":runtime["lock_sha256"],
                  "distribution_approved":False,
                  "files":{name:digest(data) for name,data in notices.items()}}:
        raise ValueError("notice manifest or lock identity mismatch")
    if len(notices)!=350:
        raise ValueError("unexpected notice count")
    return {"zip_sha256":digest(raw),"zip_bytes":len(raw),
            "payload_sha256":{name:digest(items[name]) for name in sorted(PAYLOAD)},
            "notice_count":len(notices),"runtime_evidence_bound":True,
            "validated_notice_bundle_bound":True,
            "distribution_approved":False}


def binary_disposition(candidate, exposure, instructions):
    """Reviewed incidental-byte policy, not blanket privacy clearance."""
    if exposure is None or instructions is None:
        return False
    try:
        if exposure["publication_approved"] is not False or instructions["distribution_approved"] is not False:
            return False
        rows = exposure["entries"]
        decoded = instructions["current"]
        if len(rows) != 2 or len(decoded) != 2 or {r["name"] for r in rows} != BINARIES or {r["name"] for r in decoded} != BINARIES:
            return False
        by_name = {r["name"]:r for r in decoded}
        for row in rows:
            name = row["name"]
            evidence = by_name[name]
            counts = row["pattern_counts"]
            classes = row["review_classes"]
            context = row["email_binary_context"]
            expected_hash = candidate["payload_sha256"][name]
            if row["sha256"] != expected_hash or evidence["sha256"] != expected_hash:
                return False
            if set(counts) != {"private_key","github_token","aws_key","private_ip","local_user_path","email"}:
                return False
            if any(type(n) is not int or n < 0 for n in counts.values()):
                return False
            if any(counts[k] for k in ("private_key","github_token","aws_key","private_ip")):
                return False
            if set(classes) - {"email_unclassified","hosted_runner_registry_prefix","hosted_runner_toolchain_prefix"}:
                return False
            if classes.get("email_unclassified",0) != counts["email"] or sum(classes.get(k,0) for k in ("hosted_runner_registry_prefix","hosted_runner_toolchain_prefix")) != counts["local_user_path"]:
                return False
            n = counts["email"]
            if n not in (0,1) or context["counts_agree"] is not True or context["original_pattern_occurrences"] != n or context["context_occurrences"] != n:
                return False
            if context["context_counts"] != ({"byte_executable_section_other_boundaries":1} if n else {}):
                return False
            if evidence["occurrences"] != n or evidence["instruction_evidence"] != ({"crosses_verified_instruction_boundary":1} if n else {}):
                return False
        source = exposure["email_source_comparison"]
        total = source["distinct_email_patterns"]
        return (total == int(any(r["pattern_counts"]["email"] for r in rows))
                and source["distinct_patterns_without_candidate_source_match"] == total
                and source["distinct_patterns_with_candidate_source_match"] == 0
                and source["matching_candidate_packages"] == []
                and source["scanned_bytes"] > 0 and source["skipped_files"] == 0)
    except (KeyError,TypeError,ValueError):
        return False


def redistribution_disposition(bundle, runtime, baseline):
    """Bind bounded technical disposition to the independently validated notice ZIP."""
    try:
        if (baseline.get("schema") != 1
                or baseline.get("technical_disposition") != "bounded_review_complete_for_pinned_windows_candidate"
                or baseline.get("distribution_approved") is not False
                or baseline.get("lock_sha256") != runtime["lock_sha256"]
                or baseline.get("toolchain_commit") != "0ef1bc386059596dada8fb65b50425aab2ea637a"):
            return False
        notices = read_zip(bundle, MAX_ZIP)
        if len(notices)-1 != baseline["notice_payloads"] or baseline["notice_payloads"] != 350:
            return False
        index = json.loads(notices["attribution/windows-redistribution-index.json"])
        source = json.loads(notices["attribution/apache-source-notices.json"])
        if index["lock_sha256"] != runtime["lock_sha256"] or source["lock_sha256"] != runtime["lock_sha256"]:
            return False
        rows = index["packages"]
        if len(rows) != baseline["candidate_packages"] or len({r["package"] for r in rows}) != len(rows):
            return False
        if sum(r["build_scope"] == "compiled_candidate" for r in rows) != baseline["compiled_third_party_candidates"]:
            return False
        if sum(r["build_scope"] == "inventory_only" for r in rows) != baseline["inventory_only_candidates"]:
            return False
        observed = {key:{"source_files":row["source_files"],
                         "notice_blocks":len(row["notice_blocks"]),
                         "possibly_truncated_headers":row["possibly_truncated_headers"],
                         "prefix_bytes_scanned":row["prefix_bytes_scanned"],
                         "full_source_bytes_scanned":row["full_source_bytes_scanned"],
                         "additional_full_scan_blocks":row["additional_full_scan_blocks"]}
                    for key,row in source["packages"].items()}
        return observed == baseline["source_summary"] and len(observed) == 12
    except (KeyError, TypeError, ValueError, zipfile.BadZipFile):
        return False


def validate_hold(hold):
    if (hold.get("schema")!=1 or hold.get("repository")!=REPO
            or hold.get("distribution_approved") is not False
            or not isinstance(hold.get("blockers"),list)
            or any(not isinstance(x,str) or not re.fullmatch(r"[a-z_]+",x) for x in hold["blockers"])
            or len(hold["blockers"]) != len(REQUIRED_BLOCKERS)
            or set(hold["blockers"]) != REQUIRED_BLOCKERS
            or hold.get("binary_policy") != "reviewed_instruction_boundary_v1"
            or hold.get("redistribution_policy") != "pinned_notice_review_v1"):
        raise ValueError("invalid or changed publication hold; new gate implementation required")
    return hold["blockers"]


class Tests(unittest.TestCase):
    def fixture(self):
        lock="a"*64
        notices={f"n{i}.txt":b"notice" for i in range(350)}
        manifest={"schema":1,"lock_sha256":lock,"distribution_approved":False,
                  "files":{n:digest(b) for n,b in notices.items()}}
        def pack(items):
            stream=io.BytesIO()
            with zipfile.ZipFile(stream,"w") as z:
                for n,b in items.items():
                    z.writestr(n,b)
            return stream.getvalue()
        docs={n:b"fixture" for n in PAYLOAD-BINARIES-{"THIRD_PARTY_LICENSES.zip"}}
        items={**docs,**{n:b"MZfixture" for n in BINARIES},
               "THIRD_PARTY_LICENSES.zip":pack({**notices,"MANIFEST.json":json.dumps(manifest).encode()})}
        runtime={"lock_sha256":lock,"distribution_approved":False,
                 "binaries":[{"name":n,"size":len(items[n]),"sha256":digest(items[n]),"machine":"x86_64"} for n in BINARIES]}
        items["SHA256SUMS.txt"]=("\n".join(digest(b)+"  "+n for n,b in items.items())+"\n").encode()
        raw=pack(items)
        return raw,(digest(raw)+"  "+ZIP_NAME).encode(),runtime,docs,items["THIRD_PARTY_LICENSES.zip"]

    def test_candidate(self):
        raw,sidecar,runtime,docs,bundle=self.fixture()
        report=verify_package(raw,sidecar,runtime,docs,bundle)
        self.assertTrue(report["runtime_evidence_bound"])
        self.assertTrue(report["validated_notice_bundle_bound"])
        self.assertFalse(report["distribution_approved"])
        with self.assertRaisesRegex(ValueError,"external ZIP"):
            verify_package(raw,b"bad",runtime,docs,bundle)
        runtime["binaries"][0]["sha256"]="0"*64
        with self.assertRaisesRegex(ValueError,"differs from inspected"):
            verify_package(raw,sidecar,runtime,docs,bundle)

    def test_rehashed_notice_substitution(self):
        raw,sidecar,runtime,docs,bundle=self.fixture()
        def pack(items):
            stream=io.BytesIO()
            with zipfile.ZipFile(stream,"w") as archive:
                for name,data in items.items():
                    archive.writestr(name,data)
            return stream.getvalue()
        # A substituted legal file with regenerated nested manifest and both
        # outer checksums would pass a self-consistency-only verifier.
        notices=read_zip(bundle,MAX_ZIP)
        manifest=json.loads(notices["MANIFEST.json"])
        notices["n0.txt"]=b"substituted notice"
        manifest["files"]["n0.txt"]=digest(notices["n0.txt"])
        notices["MANIFEST.json"]=json.dumps(manifest).encode()
        items=read_zip(raw,MAX_ZIP)
        items["THIRD_PARTY_LICENSES.zip"]=pack(notices)
        items["SHA256SUMS.txt"]=("\n".join(digest(items[n])+"  "+n for n in sorted(PAYLOAD))+"\n").encode()
        changed=pack(items)
        changed_sidecar=(digest(changed)+"  "+ZIP_NAME).encode()
        with self.assertRaisesRegex(ValueError,"differs from validated archive"):
            verify_package(changed,changed_sidecar,runtime,docs,bundle)

    def test_binary_disposition(self):
        raw,sidecar,runtime,docs,bundle=self.fixture()
        candidate=verify_package(raw,sidecar,runtime,docs,bundle)
        rows=[]
        decoded=[]
        for name in sorted(BINARIES):
            sha=candidate["payload_sha256"][name]
            rows.append({"name":name,"sha256":sha,
                         "pattern_counts":{"private_key":0,"github_token":0,"aws_key":0,"private_ip":0,"local_user_path":2,"email":1},
                         "review_classes":{"email_unclassified":1,"hosted_runner_registry_prefix":2},
                         "email_binary_context":{"counts_agree":True,"original_pattern_occurrences":1,"context_occurrences":1,
                                                 "context_counts":{"byte_executable_section_other_boundaries":1}}})
            decoded.append({"name":name,"sha256":sha,"occurrences":1,"instruction_evidence":{"crosses_verified_instruction_boundary":1}})
        exposure={"publication_approved":False,"entries":rows,"email_source_comparison":{"distinct_email_patterns":1,"distinct_patterns_without_candidate_source_match":1,"distinct_patterns_with_candidate_source_match":0,"matching_candidate_packages":[],"scanned_bytes":100,"skipped_files":0}}
        instructions={"distribution_approved":False,"current":decoded}
        self.assertTrue(binary_disposition(candidate,exposure,instructions))
        self.assertFalse(binary_disposition(candidate,exposure,None))
        self.assertFalse(binary_disposition(candidate,exposure,{**instructions,"current":[{**decoded[0],"sha256":"0"*64},decoded[1]]}))
        self.assertFalse(binary_disposition(candidate,exposure,{**instructions,"current":[{**decoded[0],"instruction_evidence":{"unresolved_disassembly":1}},decoded[1]]}))
        self.assertFalse(binary_disposition(candidate,{**exposure,"entries":[{**rows[0],"pattern_counts":{**rows[0]["pattern_counts"],"private_ip":1}},rows[1]]},instructions))

    def test_redistribution_disposition(self):
        baseline=json.loads((ROOT/"docs/compliance/redistribution-disposition.json").read_text(encoding="utf-8"))
        lock=baseline["lock_sha256"]
        rows=[{"package":str(i),"build_scope":"compiled_candidate" if i<162 else "inventory_only"} for i in range(174)]
        sources={k:{**v,"notice_blocks":[{} for _ in range(v["notice_blocks"])]} for k,v in baseline["source_summary"].items()}
        items={str(i):b"fixture" for i in range(348)}
        items["MANIFEST.json"]=b"fixture"
        items["attribution/windows-redistribution-index.json"]=json.dumps({"lock_sha256":lock,"packages":rows}).encode()
        items["attribution/apache-source-notices.json"]=json.dumps({"lock_sha256":lock,"packages":sources}).encode()
        def pack():
            stream=io.BytesIO()
            with zipfile.ZipFile(stream,"w") as z:
                for name,data in items.items():
                    z.writestr(name,data)
            return stream.getvalue()
        runtime={"lock_sha256":lock}
        self.assertTrue(redistribution_disposition(pack(),runtime,baseline))
        self.assertFalse(redistribution_disposition(pack(),{"lock_sha256":"wrong"},baseline))
        self.assertFalse(redistribution_disposition(pack(),runtime,{**baseline,"distribution_approved":True}))
        key=next(iter(sources))
        sources[key]["source_files"]+=1
        items["attribution/apache-source-notices.json"]=json.dumps({"lock_sha256":lock,"packages":sources}).encode()
        self.assertFalse(redistribution_disposition(pack(),runtime,baseline))

    def test_hold(self):
        blockers=sorted(REQUIRED_BLOCKERS)
        hold={"schema":1,"repository":REPO,"distribution_approved":False,"blockers":blockers,"binary_policy":"reviewed_instruction_boundary_v1","redistribution_policy":"pinned_notice_review_v1"}
        self.assertEqual(validate_hold(hold),blockers)
        for change in ({"distribution_approved":True},{"blockers":[]},{"repository":"other/repo"},
                       {"blockers":blockers[:-1]},{"blockers":blockers+blockers[:1]},
                       {"blockers":blockers[:-1]+["unrelated_review"]}):
            with self.assertRaises(ValueError):
                validate_hold({**hold,**change})


if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test",action="store_true")
    parser.add_argument("--directory",type=Path)
    parser.add_argument("--runtime-report",type=Path)
    parser.add_argument("--validated-notice-bundle",type=Path)
    parser.add_argument("--exposure-report",type=Path)
    parser.add_argument("--instruction-report",type=Path)
    parser.add_argument("--require-publication-approval",action="store_true")
    parser.add_argument("--output",type=Path)
    args=parser.parse_args()
    if args.self_test:
        if not unittest.TextTestRunner(verbosity=2).run(unittest.defaultTestLoader.loadTestsFromTestCase(Tests)).wasSuccessful():
            raise SystemExit(1)
    else:
        if not args.directory or not args.runtime_report or not args.validated_notice_bundle:
            parser.error("candidate directory, runtime report and validated notice bundle required")
        zip_path=args.directory/ZIP_NAME
        sidecar=args.directory/(ZIP_NAME+".sha256")
        if (zip_path.stat().st_size>MAX_ZIP or sidecar.stat().st_size>1024
                or args.validated_notice_bundle.stat().st_size>MAX_ZIP):
            raise ValueError("candidate asset exceeds bound")
        runtime=json.loads(args.runtime_report.read_text(encoding="utf-8"))
        docs={name:(ROOT/name).read_bytes() for name in PAYLOAD-BINARIES-{"THIRD_PARTY_LICENSES.zip"}}
        report=verify_package(zip_path.read_bytes(),sidecar.read_bytes(),runtime,docs,
                              args.validated_notice_bundle.read_bytes())
        hold=json.loads((ROOT/"docs/compliance/public-release-hold.json").read_text(encoding="utf-8"))
        report["publication_blockers"]=list(validate_hold(hold))
        def optional_report(path):
            if path is None or not path.is_file():
                return None
            if path.stat().st_size > 1024*1024:
                raise ValueError("binary report exceeds bound")
            return json.loads(path.read_text(encoding="utf-8"))
        report["binary_pattern_disposition_satisfied"]=binary_disposition(
            report,optional_report(args.exposure_report),optional_report(args.instruction_report))
        if not report["binary_pattern_disposition_satisfied"]:
            report["publication_blockers"].append(BINARY_BLOCKER)
        baseline=json.loads((ROOT/"docs/compliance/redistribution-disposition.json").read_text(encoding="utf-8"))
        report["redistribution_review_satisfied"]=redistribution_disposition(args.validated_notice_bundle.read_bytes(),runtime,baseline)
        if not report["redistribution_review_satisfied"]:
            report["publication_blockers"].append(REDISTRIBUTION_BLOCKER)
        if args.output is not None:
            with args.output.open("x",encoding="utf-8") as stream:
                json.dump(report,stream,sort_keys=True)
        print("RELEASE_CANDIDATE_VERIFIED "+json.dumps(report,sort_keys=True,separators=(",",":")))
        print("PUBLICATION_BLOCKED")
        if args.require_publication_approval:
            raise SystemExit(1)
