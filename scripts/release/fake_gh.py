"""A `gh` for the tests: answers from a state file, writes down each call and never reaches GitHub.

FakeGhCase in test_candidate_promotion.py copies it into a folder that comes first in PATH.
"""
import base64, hashlib, json, os, shutil, sys, urllib.parse
from pathlib import Path

root = Path(os.environ["FAKE_GH_ROOT"])
repo = os.environ["FAKE_GH_REPO"]
args = sys.argv[1:]
with (root / "calls.jsonl").open("a") as log:
    log.write(json.dumps(args) + "\n")

state_path = root / "state.json"

def load_state():
    if state_path.exists():
        return json.loads(state_path.read_text())
    return {"next_id": 100, "tags": {}, "tag_objects": {}, "releases": [], "latest_id": None, "faults": {}}

def save_state(state):
    state_path.write_text(json.dumps(state))

def send_list(rows, fault, per_page, slurped):
    # With page2_error the first page is out before the call fails.
    if fault == "error":
        sys.exit("HTTP 500: list")
    pages = paginate(rows, per_page, slurped)
    if fault == "bad_page":
        pages.append({"error": "not a list"})
    text = json.dumps(pages[:1] if fault == "page2_error" else pages)
    sys.stdout.write("not-json" if fault == "bad_json" else text)
    if fault == "page2_error":
        sys.exit("HTTP 500: second page")

def paginate(rows, per_page, slurp):
    if not slurp:
        return rows[:per_page]
    return [rows[i:i + per_page] for i in range(0, len(rows), per_page)] or [[]]

if args[0] == "api":
    method, url, fields, paginate_flag, slurp_flag, i = "GET", None, {}, False, False, 1
    while i < len(args):
        if args[i] == "-X":
            method, i = args[i + 1], i + 2
        elif args[i] == "-H":
            i += 2
        elif args[i] == "--paginate":
            paginate_flag, i = True, i + 1
        elif args[i] == "--slurp":
            slurp_flag, i = True, i + 1
        elif args[i] in ("-F", "-f"):
            flag, kv = args[i], args[i + 1]
            k, v = kv.split("=", 1)
            if flag == "-F" and v in ("true", "false"):
                v = (v == "true")
            fields[k] = v
            i += 2
        else:
            url, i = args[i], i + 1
    if not url or not url.startswith(f"repos/{repo}/"):
        sys.exit(f"missing or wrong repository in api url: {url!r}")
    parsed = urllib.parse.urlsplit(url)
    ep, qs = parsed.path, urllib.parse.parse_qs(parsed.query)
    per_page = int(qs.get("per_page", ["100"])[0])
    if "/workflows/" in ep:
        sys.stdout.write((root / "runs.json").read_text())
        sys.exit(0)
    if "/actions/runs/" in ep:
        sys.stdout.write((root / "run.json").read_text())
        sys.exit(0)
    state = load_state()
    faults = state.setdefault("faults", {})
    rel_ep = ep[len(f"repos/{repo}/"):]
    if rel_ep.startswith("git/ref/tags/"):
        tag = rel_ep[len("git/ref/tags/"):]
        if tag not in state["tags"]:
            sys.exit("HTTP 404: Not Found")
        sys.stdout.write(json.dumps({"ref": f"refs/tags/{tag}", "object": state["tags"][tag]}))
    elif rel_ep.startswith("git/tags/"):
        sha = rel_ep[len("git/tags/"):]
        if sha not in state["tag_objects"]:
            sys.exit("HTTP 404: Not Found")
        sys.stdout.write(json.dumps(state["tag_objects"][sha]))
    elif rel_ep == "releases" and method == "GET":
        fault = faults.get("list_releases")
        rows = [{k: v for k, v in r.items() if k != "assets"} for r in state["releases"]]
        send_list(rows, fault, per_page, paginate_flag and slurp_flag)
    elif rel_ep == "releases/latest" and method == "GET":
        match = next((r for r in state["releases"] if r["id"] == state.get("latest_id")), None)
        if match is None:
            sys.exit("HTTP 404: Not Found")
        sys.stdout.write(json.dumps({k: v for k, v in match.items() if k != "assets"}))
    elif rel_ep.startswith("releases/assets/") and method == "GET":
        aid = int(rel_ep.rsplit("/", 1)[1])
        for r in state["releases"]:
            for a in r.get("assets", []):
                if a["id"] == aid:
                    sys.stdout.buffer.write(base64.b64decode(a["content_b64"]))
                    sys.exit(0)
        sys.exit("HTTP 404: asset not found")
    elif rel_ep.startswith("releases/") and rel_ep.endswith("/assets") and method == "GET":
        rid = int(rel_ep.split("/")[1])
        fault = faults.get("list_assets")
        rel = next((r for r in state["releases"] if r["id"] == rid), None)
        if rel is None:
            sys.exit("HTTP 404: release not found")
        rows = [{k: v for k, v in a.items() if k != "content_b64"} for a in rel["assets"]]
        if "release_after_assets" in faults:
            tag = faults.pop("release_after_assets")
            state["releases"].append({"id": 9000, "tag_name": tag, "draft": False, "prerelease": False, "assets": []})
            state["latest_id"] = 9000
            save_state(state)
        if "tag_after_assets" in faults:
            action = faults.pop("tag_after_assets")
            if action["op"] == "delete":
                state["tags"].pop(action["tag"], None)
            elif action["op"] == "move":
                state["tags"][action["tag"]] = {"type": "commit", "sha": action["sha"]}
            save_state(state)
        send_list(rows, fault, per_page, paginate_flag and slurp_flag)
    elif rel_ep.startswith("releases/") and method == "GET":
        rid = int(rel_ep.split("/")[1])
        rel = next((r for r in state["releases"] if r["id"] == rid), None)
        if rel is None:
            sys.exit("HTTP 404: release not found")
        hook = faults.pop("publish_before_delete", None)
        if hook:
            rel["draft"] = False
            if not rel["prerelease"] and hook.get("set_latest"):
                state["latest_id"] = rel["id"]
            if hook.get("corrupt_asset"):
                rel["assets"][0]["digest"] = "sha256:" + ("0" * 64)
            save_state(state)
        sys.stdout.write(json.dumps({k: v for k, v in rel.items() if k != "assets"}))
    elif rel_ep.startswith("releases/") and method == "DELETE":
        rid = int(rel_ep.split("/")[1])
        if not faults.pop("keep_deleted_draft", False) and not faults.get("keep_deleted_draft_only"):
            state["releases"] = [r for r in state["releases"] if r["id"] != rid]
        save_state(state)
    elif rel_ep.startswith("releases/") and method == "PATCH":
        rid = int(rel_ep.split("/")[1])
        if "make_latest" in fields and (type(fields["make_latest"]) is not str or fields["make_latest"] not in ("true", "false", "legacy")):
            sys.exit(f"HTTP 422: make_latest must be a string, got {fields['make_latest']!r}")
        if faults.pop("patch_timeout_before", False):
            save_state(state)
            sys.exit("request timed out before taking effect")
        rel = next((r for r in state["releases"] if r["id"] == rid), None)
        if rel is None:
            sys.exit("HTTP 404: release not found")
        if "draft" in fields:
            rel["draft"] = bool(fields["draft"])
        if "prerelease" in fields:
            rel["prerelease"] = bool(fields["prerelease"])
        if fields.get("make_latest") == "true" and not rel["draft"] and not rel["prerelease"]:
            state["latest_id"] = rel["id"]
        if faults.pop("patch_corrupt_asset", False):
            rel["assets"][0]["digest"] = "sha256:" + "0" * 64
        timed_out = faults.pop("patch_timeout_after", False)
        empty_answer = faults.pop("patch_empty_response", False)
        save_state(state)
        if timed_out:
            sys.exit("request timed out after taking effect")
        if not empty_answer:
            sys.stdout.write(json.dumps({k: v for k, v in rel.items() if k != "assets"}))
    else:
        sys.exit(f"unexpected api call: {method} {ep}")
elif args[:2] == ["run", "download"]:
    if "--repo" not in args or args[args.index("--repo") + 1] != repo:
        sys.exit("missing or wrong --repo in run download")
    if args[args.index("--name") + 1] != "release-candidate":
        sys.exit("no such artifact")
    shutil.copytree(root / "candidate", args[args.index("--dir") + 1])
elif args[:2] == ["release", "create"]:
    if "--repo" not in args or args[args.index("--repo") + 1] != repo:
        sys.exit("missing or wrong --repo in release create")
    tag = args[2]
    state = load_state()
    faults = state.setdefault("faults", {})
    if "--verify-tag" in args and tag not in state["tags"]:
        sys.exit(f"tag {tag} does not exist")
    if "--notes-file" in args:
        shutil.copyfile(args[args.index("--notes-file") + 1], root / "notes.md")
    if faults.pop("keep_deleted_draft_only", False):
        save_state(state)
        sys.stdout.write(f"https://example.test/{repo}/releases/tag/{tag}\n")
        sys.exit(0)
    paths, i = [], 3
    while i < len(args):
        if args[i] in ("--repo", "--title", "--notes-file"):
            i += 2
        elif args[i].startswith("--"):
            i += 1
        else:
            paths.append(Path(args[i]))
            i += 1
    rid = state["next_id"]
    state["next_id"] += 1
    stop_n = faults.pop("stop_after_n", None)
    assets = []
    for path in (paths[:stop_n] if stop_n is not None else paths):
        raw = path.read_bytes()
        aid = state["next_id"]
        state["next_id"] += 1
        asset = {"id": aid, "name": path.name, "state": "uploaded", "size": len(raw), "content_b64": base64.b64encode(raw).decode("ascii")}
        if not faults.get("omit_digest"):
            asset["digest"] = "sha256:" + hashlib.sha256(raw).hexdigest()
        assets.append(asset)
    mutation = faults.pop("mutate_created_assets", None)
    if mutation:
        kind, target = mutation["kind"], mutation.get("target")
        if kind == "checksum":
            for a in assets:
                if a["name"] == target:
                    if "digest" in a:
                        a["digest"] = "sha256:" + ("0" * 64)
                    a["content_b64"] = base64.b64encode(b"X" * a["size"]).decode("ascii")
        elif kind == "size":
            for a in assets:
                if a["name"] == target:
                    a["size"] += 1
        elif kind == "extra":
            assets.append({"id": state["next_id"], "name": target, "state": "uploaded", "size": 1, "digest": "sha256:" + "0" * 64, "content_b64": "eA=="})
            state["next_id"] += 1
        elif kind == "missing":
            assets = [a for a in assets if a["name"] != target]
        elif kind == "half":
            for a in assets:
                if a["name"] == target:
                    a["state"] = "starter"
        elif kind == "duplicate":
            dup = next(a for a in assets if a["name"] == target)
            assets.append(dict(dup, id=state["next_id"]))
            state["next_id"] += 1
    state["releases"].append({"id": rid, "tag_name": tag, "draft": "--draft" in args, "prerelease": "--prerelease=true" in args, "assets": assets})
    save_state(state)
    if stop_n is not None:
        sys.exit(f"upload interrupted after {stop_n} files")
    sys.stdout.write(f"https://example.test/{repo}/releases/tag/{tag}\n")
else:
    sys.exit(f"unexpected gh call: {args}")
