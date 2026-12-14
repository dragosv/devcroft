#!/usr/bin/env python3
"""Deterministic generator for `agents/recipes/<name>/<version>.toml` from `agents/seed.toml`.

Run with `--check` in CI/tests to verify the committed recipes match `agents/seed.toml`.
Uses only the Python 3.11+ standard library (`tomllib`).
"""

from __future__ import annotations

import argparse
import pathlib
import sys
import tomllib

ROOT = pathlib.Path(__file__).resolve().parent.parent
SEED_PATH = ROOT / "agents" / "seed.toml"
RECIPES_DIR = ROOT / "agents" / "recipes"


def fmt_str(value: str) -> str:
    escaped = (
        value.replace("\\", "\\\\")
        .replace('"', '\\"')
        .replace("\n", "\\n")
        .replace("\r", "\\r")
        .replace("\t", "\\t")
    )
    return f'"{escaped}"'


def fmt_val(value: object) -> str:
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, int):
        return str(value)
    if isinstance(value, str):
        return fmt_str(value)
    if isinstance(value, list):
        return "[" + ", ".join(fmt_val(item) for item in value) + "]"
    raise TypeError(f"unsupported TOML scalar/array value: {value!r}")


def emit_kv_section(lines: list[str], header: str, data: dict[str, object]) -> None:
    if not data:
        return
    lines.append(f"[{header}]")
    for key in sorted(data):
        lines.append(f"{key} = {fmt_val(data[key])}")
    lines.append("")


def render_recipe(recipe: dict[str, object], registry_info: dict[str, object]) -> str:
    lines: list[str] = [
        "# Generated from agents/seed.toml by scripts/gen-agent-recipes.py; do not edit by hand.",
        f"# upstream={registry_info['repository']} tag={registry_info['tag']} revision={registry_info['revision']}",
        "schema_version = 1",
        f"name = {fmt_str(recipe['name'])}",
        f"version = {fmt_str(recipe['version'])}",
        f"acp = {fmt_val(recipe['acp'])}",
        f"state_paths = {fmt_val(recipe['state_paths'])}",
        f"reserved_env = {fmt_val(recipe.get('reserved_env', []))}",
        f"hosts = {fmt_val(sorted(recipe.get('hosts', [])))}",
        f"default_auth = {fmt_str(recipe['default_auth'])}",
        "",
    ]

    components = dict(recipe.get("components", {}))
    emit_kv_section(lines, "components", components)

    entrypoints = dict(recipe.get("entrypoints", {}))
    lines.append("[entrypoints]")
    lines.append(f"interactive = {fmt_val(entrypoints['interactive'])}")
    if "acp" in entrypoints:
        lines.append(f"acp = {fmt_val(entrypoints['acp'])}")
    lines.append("")

    launch = dict(recipe.get("launch", {}))
    launch_env = dict(launch.get("env", {}))
    if launch_env:
        emit_kv_section(lines, "launch.env", launch_env)

    requires = dict(recipe.get("requires", {}))
    top_requires = {k: v for k, v in requires.items() if not isinstance(v, dict)}
    emit_kv_section(lines, "requires", top_requires)
    for platform in sorted(k for k, v in requires.items() if isinstance(v, dict)):
        emit_kv_section(lines, f"requires.{platform}", dict(requires[platform]))

    auth = dict(recipe.get("auth", {}))
    for mode in sorted(auth):
        mode_cfg = dict(auth[mode])
        top_auth = {k: v for k, v in mode_cfg.items() if k not in ("broker", "state")}
        emit_kv_section(lines, f"auth.{mode}", top_auth)
        if "broker" in mode_cfg:
            lines.append(f"[auth.{mode}.broker]")
            for key in ("host", "header", "env", "endpoint_env", "placeholder", "endpoint_args"):
                if key in mode_cfg["broker"]:
                    lines.append(f"{key} = {fmt_val(mode_cfg['broker'][key])}")
            lines.append("")
        state = dict(mode_cfg.get("state", {}))
        for platform in sorted(state):
            emit_kv_section(lines, f"auth.{mode}.state.{platform}", dict(state[platform]))

    platforms = dict(recipe.get("platforms", {}))
    for platform in sorted(platforms):
        artifacts = sorted(
            platforms[platform]["artifacts"],
            key=lambda a: (a.get("dest", ""), a["url"], a["sha256"]),
        )
        for artifact in artifacts:
            lines.append(f"[[platforms.{platform}.artifacts]]")
            for key in (
                "url",
                "sha256",
                "layout",
                "archive_format",
                "dest",
                "arch",
                "min_os",
                "libc",
                "macos_signature",
            ):
                if key in artifact:
                    lines.append(f"{key} = {fmt_val(artifact[key])}")
            lines.append("")

    return "\n".join(lines).rstrip() + "\n"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--check",
        action="store_true",
        help="verify committed recipes match seed.toml without modifying files",
    )
    args = parser.parse_args()

    seed = tomllib.loads(SEED_PATH.read_text(encoding="utf-8"))
    if seed.get("schema_version") != 1:
        print(f"error: unsupported seed schema_version {seed.get('schema_version')!r}", file=sys.stderr)
        return 1

    registries = seed.get("registries", {})
    expected_files: dict[pathlib.Path, str] = {}
    for recipe in seed.get("recipes", []):
        registry = recipe["registry"]
        reg_info = registries[registry]
        target = RECIPES_DIR / recipe["name"] / f"{recipe['version']}.toml"
        expected_files[target] = render_recipe(recipe, reg_info)

    if args.check:
        actual_files = set(RECIPES_DIR.glob("*/*.toml")) if RECIPES_DIR.exists() else set()
        if actual_files != set(expected_files):
            missing = sorted(str(p.relative_to(ROOT)) for p in set(expected_files) - actual_files)
            extra = sorted(str(p.relative_to(ROOT)) for p in actual_files - set(expected_files))
            print(f"recipe set drift: missing={missing} extra={extra}", file=sys.stderr)
            return 1
        for path, expected in sorted(expected_files.items()):
            actual = path.read_text(encoding="utf-8") if path.exists() else None
            if actual != expected:
                print(f"recipe drift in {path.relative_to(ROOT)}", file=sys.stderr)
                return 1
        print(f"ok: {len(expected_files)} recipe(s) match agents/seed.toml")
        return 0

    for path, content in sorted(expected_files.items()):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
        print(f"wrote {path.relative_to(ROOT)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
