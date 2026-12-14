"""Operator backup, restore, and schema-init CLI for the Longhouse catalog."""

from __future__ import annotations

import argparse
import asyncio
import json
from pathlib import Path

import zerg.bootstrap_sqlite  # noqa: F401  # pin sqlite before SQLAlchemy imports


async def _request_backup(args: argparse.Namespace) -> dict[str, object]:
    from zerg.catalogd.client import CatalogClient

    client = CatalogClient(args.socket)
    try:
        return await client.call(
            "backup.snapshot.create.v2",
            {"output_dir": str(args.output.expanduser().resolve()), "data_root": str(args.data_root.expanduser().resolve())},
            timeout_seconds=args.timeout,
        )
    finally:
        await client.close()


def _operator_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="python -m zerg.catalogd", description="Catalog operator commands")
    commands = parser.add_subparsers(dest="command", required=True)
    backup = commands.add_parser("backup", help="publish an exact online restore point through catalogd")
    backup.add_argument("--socket", type=Path, required=True)
    backup.add_argument("--data-root", type=Path, required=True, help="root containing raw/ and media/ objects")
    backup.add_argument("--output", type=Path, required=True, help="empty/new restore-point directory")
    backup.add_argument("--timeout", type=float, default=3_600.0)
    verify = commands.add_parser("verify", help="verify a published catalog snapshot and object set")
    verify.add_argument("--manifest", type=Path, required=True)
    verify.add_argument("--data-root", type=Path, required=True)
    staged = commands.add_parser("verify-staged", help="check a frozen catalog and staged v2 objects against a trusted catalog digest")
    staged.add_argument("--catalog", type=Path, required=True)
    staged.add_argument("--sha256", required=True)
    staged.add_argument("--data-root", type=Path, required=True)
    transfer = commands.add_parser("prepare-transfer", help="prepare a separate catalog and NUL-delimited v2 object list for rsync --from0")
    transfer.add_argument("--catalog", type=Path, required=True, help="frozen standalone catalog")
    transfer.add_argument("--sha256", required=True)
    transfer.add_argument("--data-root", type=Path, required=True)
    transfer.add_argument("--output", type=Path, required=True, help="new directory outside the object root")
    restore = commands.add_parser("restore-rehearsal", help="copy critical files into a blank root and verify them")
    restore.add_argument("--manifest", type=Path, required=True)
    restore.add_argument("--source-data-root", type=Path, required=True)
    restore.add_argument("--destination", type=Path, required=True)
    restore.add_argument(
        "--catalog-destination",
        type=Path,
        help="deployed catalog database path inside --destination (for example /data/longhouse-live.db)",
    )
    pack = commands.add_parser("pack", help="build and verify a compressed frozen tenant in a new directory")
    pack.add_argument("--catalog", type=Path, required=True)
    pack.add_argument("--sha256", required=True)
    pack.add_argument("--data-root", type=Path, required=True)
    pack.add_argument("--history", type=Path, help="optional frozen historical tree")
    pack.add_argument("--output", type=Path, required=True)
    unpack = commands.add_parser("restore-pack", help="restore a working catalog and immutable base in a new directory")
    unpack.add_argument("--extract-history", action="store_true", help="also materialize the old archive tree")
    unpack.add_argument("--source", type=Path, required=True)
    unpack.add_argument("--sha256", required=True)
    unpack.add_argument("--output", type=Path, required=True)
    init_schema = commands.add_parser("init-schema", help="initialize or upgrade catalog SQLite schema")
    init_schema.add_argument("--database", type=Path, required=True)
    return parser


def main() -> int:
    args = _operator_parser().parse_args()
    if args.command == "init-schema":
        from zerg.catalogd.schema import create_catalog_engine
        from zerg.catalogd.schema import initialize_catalog_schema

        engine = create_catalog_engine(args.database)
        try:
            initialize_catalog_schema(engine)
        finally:
            engine.dispose()
        return 0

    from zerg.catalogd.backup import restore_rehearsal
    from zerg.catalogd.backup import verify_restore_point

    if args.command == "pack":
        from zerg.catalogd.pack import pack_snapshot

        result = pack_snapshot(
            snapshot=args.catalog, expected_sha256=args.sha256, data_root=args.data_root, history=args.history, output=args.output
        )
    elif args.command == "restore-pack":
        from zerg.catalogd.pack import restore_pack

        result = restore_pack(source=args.source, expected_sha256=args.sha256, output=args.output, extract_history=args.extract_history)
    elif args.command == "prepare-transfer":
        from zerg.catalogd.transfer import prepare_transfer

        result = prepare_transfer(snapshot=args.catalog, data_root=args.data_root, expected_sha256=args.sha256, output=args.output)
    elif args.command == "verify-staged":
        from zerg.catalogd.backup import verify_staged

        result = verify_staged(snapshot=args.catalog, data_root=args.data_root, expected_sha256=args.sha256)
    elif args.command == "backup":
        result = asyncio.run(_request_backup(args))
    elif args.command == "verify":
        result = verify_restore_point(manifest_path=args.manifest, data_root=args.data_root)
    else:
        result = restore_rehearsal(
            manifest_path=args.manifest,
            source_data_root=args.source_data_root,
            destination_root=args.destination,
            catalog_destination=args.catalog_destination,
        )
    print(json.dumps(result, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
