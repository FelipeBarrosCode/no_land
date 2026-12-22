# SPDX-License-Identifier: GPL-3.0-only
# Embedded after the synthetic helper validates its local config and operands.
if method == "rcd":
    import base64, http.server, socketserver, urllib.parse
    if args[:3] != ["--rc-addr", "unix://s", "--rc-no-auth=false"]:
        reject("fixture requires authenticated private socket")
    auth = "Basic " + base64.b64encode(("backup:" + os.environ["RCLONE_RC_PASS"]).encode()).decode()
    jobs = {}
    def entry(path):
        return {"Path":path.relative_to(repository).as_posix(), "Size":path.stat().st_size,
                "IsDir":path.is_dir()}
    class Handler(http.server.BaseHTTPRequestHandler):
        def reply(self, value, status=200):
            data = value if isinstance(value, bytes) else json.dumps(value).encode()
            self.send_response(status)
            self.send_header("Content-Length",str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        def log_message(self,*args):
            pass
        def do_GET(self):
            if self.headers.get("Authorization") != auth:
                return self.reply({},403)
            fs, key = urllib.parse.unquote(self.path[2:]).split("]/",1)
            path = within(remote(fs) / key,repository)
            if path.is_file():
                return self.reply(path.read_bytes())
            self.reply({"error":"failed to find object: object not found","status":404,"path":key},404)
        def do_POST(self):
            if self.headers.get("Authorization") != auth:
                return self.reply({},403)
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            if self.path in ("/operations/stat","/operations/list"):
                path = within(remote(body["fs"]) / body["remote"],repository)
                if self.path.endswith("/stat"):
                    return self.reply({"item":entry(path) if path.exists() else None})
                return self.reply({"list":[entry(within(p,repository)) for p in path.rglob("*")]})
            if self.path == "/sync/copy":
                source, target = operand(body["srcFs"]),remote(body["dstFs"])
                group = body["_group"]
                records = jobs[group] = []
                for p in source.rglob("*"):
                    if not p.is_file(): continue
                    name = p.relative_to(source).as_posix()
                    data = within(p,root).read_bytes()
                    dst = within(target / name,repository)
                    if body["_config"]["Immutable"] and dst.exists():
                        if dst.read_bytes()!=data: return self.reply({"error":"immutable conflict"},409)
                        continue
                    dst.parent.mkdir(parents=True,exist_ok=True)
                    dst.write_bytes(data)
                    records.append(dict(group=group,checked=False,error="",what="transferring",
                                        name=name,bytes=len(data),size=len(data)))
                return self.reply({"jobid":len(jobs)})
            if self.path == "/job/status":
                i = body["jobid"]
                return self.reply(dict(id=i,group=list(jobs)[i-1],finished=True,success=True,error=""))
            records = jobs[body["group"]]
            if self.path == "/core/stats":
                return self.reply({"bytes":sum(r["bytes"] for r in records)})
            if self.path == "/core/transferred":
                return self.reply({"transferred":records})
            if self.path == "/core/stats-delete": return self.reply({})
            self.reply({},400)
    with (root / "rclone-commands.jsonl").open("a") as log:
        log.write(json.dumps({"method":method}) + "\n")
    with socketserver.UnixStreamServer("s",Handler) as server:
        server.serve_forever()
    sys.exit(0)
