"""Name export branches for oasdiff and compare the stream older clients can request."""

import json
from pathlib import Path
import sys


def has_procedures(operation):
    return any(p.get("in") == "query" and p.get("name") == "procedures"
               for p in operation.get("parameters", []))


def name_records(document, default_only):
    schemas = document["components"]["schemas"]
    union = schemas["ExportLine"]["oneOf"]
    default = []
    for index, branch in enumerate(union):
        # oasdiff matches inline oneOf branches by equality. Naming them by their
        # record tag lets it compare changes inside TaskView (in either direction).
        tag, = branch["allOf"][1]["properties"]["record"]["enum"]
        name = f"ComparisonExportRecord_{tag}"
        if name in schemas:
            raise ValueError(f"duplicate record or component {name}")
        schemas[name] = branch
        union[index] = {"$ref": f"#/components/schemas/{name}"}
        if tag != "procedure":
            default.append(union[index])
    if default_only:
        # Before procedures=true existed an exporter could only request this
        # stream. Import still checks every branch, including the new one.
        media = document["paths"]["/v1/export"]["get"]["responses"]["200"]["content"]
        stream = media["application/x-ndjson"]
        if stream["itemSchema"] != {"$ref": "#/components/schemas/ExportLine"}:
            raise ValueError("unexpected export item schema")
        stream["itemSchema"] = {"oneOf": default}


def main(base_file, revision_file):
    files = [Path(base_file), Path(revision_file)]
    base, revision = (json.loads(path.read_text()) for path in files)
    before, after = (doc["paths"]["/v1/export"]["get"] for doc in (base, revision))
    name_records(base, False)
    name_records(revision, not has_procedures(before) and has_procedures(after))
    for path, doc in zip(files, (base, revision)):
        path.write_text(json.dumps(doc))


if __name__ == "__main__":
    main(*sys.argv[1:])
