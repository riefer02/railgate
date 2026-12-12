#!/usr/bin/env python3
"""Validate the shared contracts with real validators.

`cargo test` checks the shape the Rust projections produce. This script checks
the documents themselves: each JSON Schema is a valid schema, the checked-in
example validates against it, and both OpenAPI documents are valid 3.x.

Run through `just schema-check` (which keeps a venv under `.local/`) or install
`scripts/requirements-ci.txt` in CI.
"""

from __future__ import annotations

import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
EVIDENCE_SCHEMA = ROOT / "schemas" / "evidence-event.v1.json"
EVIDENCE_EXAMPLE = ROOT / "schemas" / "evidence-event.v1.example.jsonl"
EVAL_CASE_SCHEMA = ROOT / "schemas" / "eval-case.v1.json"
EVAL_CASE_EXAMPLE = ROOT / "schemas" / "eval-case.v1.example.json"
EVAL_RESULT_SCHEMA = ROOT / "schemas" / "eval-result.v1.json"
EVAL_RESULT_EXAMPLE = ROOT / "schemas" / "eval-result.v1.example.json"
OPENAPI_DOCUMENTS = (
    ROOT / "schemas" / "job-api.v1.yaml",
    ROOT / "docs" / "openapi.yaml",
)

# schema, example, one JSON document per line
SCHEMAS = (
    (EVIDENCE_SCHEMA, EVIDENCE_EXAMPLE, True),
    (EVAL_CASE_SCHEMA, EVAL_CASE_EXAMPLE, False),
    (EVAL_RESULT_SCHEMA, EVAL_RESULT_EXAMPLE, False),
)


def fail(message: str) -> None:
    print(f"schema check failed: {message}", file=sys.stderr)
    raise SystemExit(1)


def load_dependencies():
    try:
        import yaml
        from jsonschema import Draft202012Validator, FormatChecker
        from openapi_spec_validator import validate
    except ImportError:
        fail(
            "missing validator dependencies; run "
            "`pip install -r scripts/requirements-ci.txt`"
        )

    return yaml, Draft202012Validator, FormatChecker, validate


def load_documents(path: Path, jsonl: bool) -> list[dict]:
    try:
        raw = path.read_text()
    except OSError as error:
        fail(f"{path}: {error}")

    if jsonl:
        documents = []
        for line_number, line in enumerate(raw.splitlines(), 1):
            if not line.strip():
                continue
            try:
                documents.append(json.loads(line))
            except json.JSONDecodeError as error:
                fail(f"{path}:{line_number}: {error}")
        return documents

    try:
        return [json.loads(raw)]
    except json.JSONDecodeError as error:
        fail(f"{path}: {error}")


def check_schema(
    validator_class, format_checker, schema_path: Path, example_path: Path, jsonl: bool
) -> int:
    try:
        schema = json.loads(schema_path.read_text())
    except json.JSONDecodeError as error:
        fail(f"{schema_path}: {error}")

    try:
        validator_class.check_schema(schema)
    except Exception as error:  # jsonschema.SchemaError
        fail(f"{schema_path}: not a valid JSON Schema: {error}")

    validator = validator_class(schema, format_checker=format_checker)
    documents = load_documents(example_path, jsonl)
    if not documents:
        fail(f"{example_path}: no examples to validate")

    for index, document in enumerate(documents, 1):
        errors = sorted(
            validator.iter_errors(document), key=lambda error: list(error.absolute_path)
        )
        for error in errors:
            location = "$"
            for part in error.absolute_path:
                location += f"[{part}]" if isinstance(part, int) else f".{part}"
            fail(f"{example_path}:{index}: {location}: {error.message}")

    return len(documents)


def check_openapi(yaml, validate) -> None:
    for document in OPENAPI_DOCUMENTS:
        try:
            specification = yaml.safe_load(document.read_text())
        except yaml.YAMLError as error:
            fail(f"{document}: {error}")

        version = str(specification.get("openapi", ""))
        if not version.startswith("3."):
            fail(f"{document}: expected OpenAPI 3.x, found `{version or 'none'}`")

        try:
            validate(specification)
        except Exception as error:  # openapi-spec-validator raises several types
            fail(f"{document}: {error}")


def main() -> None:
    yaml, Draft202012Validator, FormatChecker, validate = load_dependencies()
    checked = []
    for schema, example, jsonl in SCHEMAS:
        count = check_schema(
            Draft202012Validator, FormatChecker(), schema, example, jsonl
        )
        checked.append(f"{schema.name} ({count})")

    check_openapi(yaml, validate)
    print(
        "schemas ok: "
        + ", ".join(checked)
        + f", and {len(OPENAPI_DOCUMENTS)} OpenAPI documents"
    )


if __name__ == "__main__":
    main()
