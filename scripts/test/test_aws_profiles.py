# SPDX-FileCopyrightText: 2026 Nils DEYBACH
# SPDX-License-Identifier: MIT
"""Check which identity signs each AWS store's startup requests."""

import json
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Thread

import pytest
from lore_server import allocate_free_port, generate_server_config, lore_local_server


@contextmanager
def _recording_endpoint():
    identities: set[tuple[str, str]] = set()

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: object) -> None:
            pass

        def record(self, resource: str) -> None:
            key = self.headers["Authorization"].split("Credential=")[1].split("/")[0]
            identities.add((resource, key))
            self.send_response(200)
            self.end_headers()

        def do_HEAD(self) -> None:
            self.record(self.path)

        def do_POST(self) -> None:
            body = self.rfile.read(int(self.headers["Content-Length"]))
            self.record(json.loads(body)["TableName"])

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", identities
        finally:
            server.shutdown()
            thread.join()


@pytest.fixture
def startup_identities(
    request, tmp_path_factory, lore_server_executable_path, immutable_override
):
    ports = {
        name: allocate_free_port() for name in ("quic", "grpc", "http", "internal")
    }
    root, env = generate_server_config(request, tmp_path_factory, ports)
    credentials = root / "credentials"
    credentials.write_text(
        "".join(
            f"[{name}]\naws_access_key_id = {name}\naws_secret_access_key = test\n"
            for name in ("objects", "index", "mutable", "locks")
        )
    )
    env = {
        key: value
        for key, value in env.items()
        if not key.upper().startswith(("AWS_", "LORE__PLUGINS__AWS__"))
    }
    env.update(
        AWS_REGION="us-east-1",
        AWS_EC2_METADATA_DISABLED="true",
        AWS_SHARED_CREDENTIALS_FILE=str(credentials),
        AWS_ACCESS_KEY_ID="ambient",
        AWS_SECRET_ACCESS_KEY="test",
        AWS_PROFILE="mutable",
        LORE_CONFIG_PATH=str(root / "lore-server/config"),
        LORE__IMMUTABLE_STORE__MODE="aws",
        LORE__MUTABLE_STORE__MODE="aws",
        LORE__LOCK_STORE__MODE="aws",
    )
    with _recording_endpoint() as (endpoint, identities):
        with (root / "lore-server/config/gha.toml").open("a") as config:
            config.write(f"""
[plugins.aws]
dynamodb_endpoint_url = "{endpoint}"

[plugins.aws.immutable_store]
s3_endpoint_url = "{endpoint}"
s3_force_path_style = true
s3_bucket = "bucket"
{immutable_override}
dynamodb_fragments_table = "fragments"
dynamodb_fragment_state_table = "state"

[plugins.aws.mutable_store]
dynamodb_table = "mutable-table"
dynamodb_profile = "mutable"

[plugins.aws.lock_store]
dynamodb_table = "legacy"
causal_dynamodb_table = "causal"
dynamodb_profile = "locks"
""")
        with contextmanager(lore_local_server)(root, env, lore_server_executable_path):
            yield identities


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("immutable_override", "bucket_key", "index_key"),
    [
        ('s3_profile = "objects"', "objects", "ambient"),
        ('dynamodb_profile = "index"', "ambient", "index"),
    ],
)
def test_aws_profiles_are_independent_in_one_region(
    startup_identities, bucket_key, index_key
):
    assert startup_identities == {
        ("/bucket", bucket_key),
        ("fragments", index_key),
        ("state", index_key),
        ("mutable-table", "mutable"),
        ("legacy", "locks"),
        ("causal", "locks"),
    }
