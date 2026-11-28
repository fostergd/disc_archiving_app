"""Owner-only public preview publication. Normal CI runs synthetic tests only."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

REPO = "fostergd/disc_archiving_app"
OWNER = "fostergd"
LEGACY_ID = 459977875
LEGACY_TAG = "preview-96e0ec3dc921-45907196171-1"
ACK = "PUBLISH REVIEWED WINDOWS PREVIEW"
ZIP = "disc-archive-windows-x64-preview.zip"
NAMES = {ZIP, ZIP+".sha256"}
BLOCKERS = {"legacy_release_disposition", "owner_release_authorization"}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def context(env):
    sha = env.get("GITHUB_SHA","")
    require(env.get("GITHUB_REPOSITORY") == REPO and env.get("GITHUB_REF") == "refs/heads/main"
            and env.get("GITHUB_EVENT_NAME") == "workflow_dispatch"
            and env.get("GITHUB_ACTOR") == OWNER and env.get("GITHUB_TRIGGERING_ACTOR") == OWNER
            and env.get("GITHUB_RUN_ATTEMPT") == "1", "owner-only first-attempt main dispatch required")
    require(re.fullmatch(r"[0-9a-f]{40}",sha) and env.get("EXPECTED_MAIN_SHA") == sha
            and env.get("RELEASE_CONFIRMATION") == ACK
            and re.fullmatch(r"[0-9]+",env.get("GITHUB_RUN_ID","")), "exact SHA and explicit confirmation required")
    return sha, "preview-"+sha[:12]+"-"+env["GITHUB_RUN_ID"]+"-1"


def validate_remote(repo, head, runs, legacy, sha):
    require(repo.get("full_name") == REPO and repo.get("visibility") == "public"
            and repo.get("private") is False and repo.get("owner",{}).get("login") == OWNER,
            "repository visibility or owner changed")
    require(head.get("ref") == "refs/heads/main" and head.get("object",{}).get("sha") == sha,
            "main moved since owner approval")
    require(any(x.get("head_sha") == sha and x.get("head_branch") == "main"
                and x.get("event") == "push" and x.get("status") == "completed"
                and x.get("conclusion") == "success" for x in runs.get("workflow_runs",[])),
            "exact-SHA successful main push CI required")
    require(legacy.get("id") == LEGACY_ID and legacy.get("tag_name") == LEGACY_TAG
            and (legacy.get("draft") is True or legacy.get("assets") == []),
            "legacy preview must be a verified draft or have no downloadable release assets")


def gh(*args):
    proc = subprocess.run(["gh",*args],stdout=subprocess.PIPE,stderr=subprocess.PIPE,
                          encoding="utf-8",errors="replace",timeout=180)
    require(proc.returncode == 0, "GitHub CLI operation failed; inspect repository state before retrying")
    return proc.stdout


def api(path,*args):
    return json.loads(gh("api",path,*args))


def remote(sha):
    validate_remote(api("repos/"+REPO),api("repos/"+REPO+"/git/ref/heads/main"),
                    api("repos/"+REPO+"/actions/workflows/windows.yml/runs?head_sha="+sha+"&event=push&per_page=50"),
                    api("repos/"+REPO+"/releases/"+str(LEGACY_ID)),sha)


def sha256(path):
    require(path.is_file() and path.stat().st_size <= 128*1024*1024,"invalid release asset")
    return hashlib.sha256(path.read_bytes()).hexdigest()


def assets(directory, report):
    require(report.get("distribution_approved") is False
            and report.get("binary_pattern_disposition_satisfied") is True
            and report.get("redistribution_review_satisfied") is True
            and report.get("runtime_evidence_bound") is True
            and report.get("validated_notice_bundle_bound") is True
            and report.get("notice_count") == 350
            and sorted(report.get("publication_blockers",[])) == sorted(BLOCKERS),
            "candidate has unresolved technical blockers")
    zip_path,sidecar = directory/ZIP,directory/(ZIP+".sha256")
    digest = sha256(zip_path)
    require(report.get("zip_sha256") == digest and report.get("zip_bytes") == zip_path.stat().st_size
            and sidecar.stat().st_size <= 1024
            and sidecar.read_text(encoding="ascii").strip() == digest+"  "+ZIP,
            "release assets differ from validated candidate")
    return {p.name:{"sha256":sha256(p),"size":p.stat().st_size} for p in (zip_path,sidecar)}


def check_release(release, tag, expected, draft):
    require(release.get("tag_name") == tag and release.get("draft") is draft
            and release.get("prerelease") is True,"unexpected release state")
    rows = release.get("assets",[])
    require(len(rows) == 2 and {x.get("name") for x in rows} == NAMES,"unexpected release asset set")
    for row in rows:
        asset = expected[row["name"]]
        require(row.get("state") == "uploaded" and row.get("size") == asset["size"]
                and row.get("digest") == "sha256:"+asset["sha256"],"remote asset identity mismatch")


def publish(directory, report):
    sha,tag = context(os.environ)
    expected = assets(directory, report)
    remote(sha)
    # Unique create-only tag. Failures stop without deleting or replacing anything.
    created = api("repos/"+REPO+"/git/refs","--method","POST","-f","ref=refs/tags/"+tag,"-f","sha="+sha)
    require(created.get("ref") == "refs/tags/"+tag and created.get("object",{}).get("sha") == sha,
            "created tag identity mismatch")
    notes = ("Unsigned Windows x64 portable evaluation preview. Tested commit: "+sha+
             ". Verify the ZIP SHA-256 and internal SHA256SUMS.txt. Third-party notices are included. "
             "Interactive GUI and physical optical acceptance remain pending. Use disposable fixtures and expendable media.")
    gh("release","create",tag,str(directory/ZIP),str(directory/(ZIP+".sha256")),
       "--repo",REPO,"--verify-tag","--draft","--prerelease","--latest=false",
       "--title","Disc Archive Studio Windows x64 preview "+sha[:12],"--notes",notes)
    view = json.loads(gh("release","view",tag,"--repo",REPO,"--json","databaseId,isDraft,tagName"))
    require(view.get("isDraft") is True and view.get("tagName") == tag and type(view.get("databaseId")) is int,
            "new draft identity mismatch")
    path = "repos/"+REPO+"/releases/"+str(view["databaseId"])
    check_release(api(path),tag,expected,True)
    with tempfile.TemporaryDirectory() as tmp:
        gh("release","download",tag,"--repo",REPO,"--dir",tmp,"--pattern",ZIP,"--pattern",ZIP+".sha256")
        for name,asset in expected.items():
            p = Path(tmp)/name
            require(sha256(p) == asset["sha256"] and p.stat().st_size == asset["size"],
                    "downloaded draft asset differs")
    remote(sha)
    require(assets(directory,report) == expected,"local assets changed")
    require(api("repos/"+REPO+"/git/ref/tags/"+tag).get("object",{}).get("sha") == sha,"release tag moved")
    check_release(api(path),tag,expected,True)
    gh("release","edit",tag,"--repo",REPO,"--draft=false","--prerelease","--latest=false")
    check_release(api(path),tag,expected,False)
    print("PUBLIC_PREVIEW_PUBLISHED "+tag)


class Tests(unittest.TestCase):
    def test_context(self):
        sha = "a"*40
        env = {"GITHUB_REPOSITORY":REPO,"GITHUB_REF":"refs/heads/main","GITHUB_EVENT_NAME":"workflow_dispatch",
               "GITHUB_ACTOR":OWNER,"GITHUB_TRIGGERING_ACTOR":OWNER,"GITHUB_RUN_ATTEMPT":"1",
               "GITHUB_SHA":sha,"EXPECTED_MAIN_SHA":sha,"RELEASE_CONFIRMATION":ACK,"GITHUB_RUN_ID":"123"}
        self.assertEqual(context(env),(sha,"preview-"+sha[:12]+"-123-1"))
        for k in env:
            with self.assertRaises(ValueError):
                context({**env,k:"wrong"})
        with self.assertRaises(ValueError):
            context({**env,"GITHUB_RUN_ATTEMPT":"2"})

    def test_remote(self):
        sha = "a"*40
        repo = {"full_name":REPO,"visibility":"public","private":False,"owner":{"login":OWNER}}
        head = {"ref":"refs/heads/main","object":{"sha":sha}}
        run = {"head_sha":sha,"head_branch":"main","event":"push","status":"completed","conclusion":"success"}
        runs = {"workflow_runs":[run]}
        legacy = {"id":LEGACY_ID,"tag_name":LEGACY_TAG,"draft":True,"assets":[{}]}
        validate_remote(repo,head,runs,legacy,sha)
        validate_remote(repo,head,runs,{**legacy,"draft":False,"assets":[]},sha)
        for bad in ({**legacy,"draft":False},{**legacy,"id":1},{**legacy,"tag_name":"wrong"}):
            with self.assertRaises(ValueError):
                validate_remote(repo,head,runs,bad,sha)
        with self.assertRaises(ValueError):
            validate_remote(repo,{**head,"object":{"sha":"b"*40}},runs,legacy,sha)
        with self.assertRaises(ValueError):
            validate_remote(repo,head,{"workflow_runs":[{**run,"event":"workflow_dispatch"}]},legacy,sha)
        with self.assertRaises(ValueError):
            validate_remote({**repo,"private":True},head,runs,legacy,sha)

    def test_assets(self):
        with tempfile.TemporaryDirectory() as tmp:
            d=Path(tmp)
            (d/ZIP).write_bytes(b"fixture")
            h=sha256(d/ZIP)
            (d/(ZIP+".sha256")).write_text(h+"  "+ZIP,encoding="ascii")
            report={"distribution_approved":False,"binary_pattern_disposition_satisfied":True,
                    "redistribution_review_satisfied":True,"runtime_evidence_bound":True,
                    "validated_notice_bundle_bound":True,"notice_count":350,
                    "publication_blockers":sorted(BLOCKERS),"zip_sha256":h,"zip_bytes":7}
            expected=assets(d,report)
            release={"tag_name":"fixture","draft":True,"prerelease":True,
                     "assets":[{"name":n,"size":a["size"],"digest":"sha256:"+a["sha256"],"state":"uploaded"}
                               for n,a in expected.items()]}
            check_release(release,"fixture",expected,True)
            with self.assertRaises(ValueError):
                check_release({**release,"assets":release["assets"][:1]},"fixture",expected,True)
            for k in ("binary_pattern_disposition_satisfied","redistribution_review_satisfied",
                      "runtime_evidence_bound","validated_notice_bundle_bound"):
                with self.assertRaises(ValueError):
                    assets(d,{**report,k:False})
            with self.assertRaises(ValueError):
                assets(d,{**report,"publication_blockers":[]})
            (d/ZIP).write_bytes(b"changed")
            with self.assertRaises(ValueError):
                assets(d,report)


if __name__ == "__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test",action="store_true")
    parser.add_argument("--preflight",action="store_true")
    parser.add_argument("--directory",type=Path)
    parser.add_argument("--candidate-report",type=Path)
    args=parser.parse_args()
    if args.self_test:
        if not unittest.TextTestRunner(verbosity=2).run(unittest.defaultTestLoader.loadTestsFromTestCase(Tests)).wasSuccessful():
            raise SystemExit(1)
    elif args.preflight:
        sha,_=context(os.environ)
        remote(sha)
        print("OWNER_RELEASE_PREFLIGHT_PASS")
    elif args.directory and args.candidate_report:
        require(args.candidate_report.stat().st_size <= 1024*1024,"candidate report exceeds bound")
        publish(args.directory,json.loads(args.candidate_report.read_text(encoding="utf-8")))
    else:
        parser.error("specify --self-test, --preflight, or directory and candidate report")
