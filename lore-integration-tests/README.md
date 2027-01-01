# Lore Integration Tests

This module currently contains the following tests:

## AWS Store Tests

These tests exercise the AWS store against "real" AWS resources (where "real" in this case means
local approximations of S3 and DynamoDB). In this case we're using [RustFS](https://rustfs.com/) as
an approximation of S3
and [DynamoDB-Local](https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/DynamoDBLocal.html)
for DynamoDB. See [ADR-00059](../docs/developing/decisions/00059-s3-test-double.md) for why the S3
stand-in is RustFS and not MinIO.

### Running Locally

Due to their dependence on an external resource, the AWS store integration tests are gated behind a
Cargo feature to ensure that they are not run as part a normal `cargo test` invocation. Before
running the integration tests you must first ensure there are resources available to test against.
The easiest way to do this is use Docker Compose and the
provided [compose.yaml](./compose.yaml) to start up the necessary services:

From the root of the repo just run:

```shell
$ docker compose --file lore-integration-tests/compose.yaml up
```

This will start up both RustFS and DynamoDB local. RustFS will run on port 9000 with
its console on port 9001 (accessible via <http://localhost:9001/rustfs/console/>, the login info is
found in `RUSTFS_ACCESS_KEY` and `RUSTFS_SECRET_KEY` in the compose.yaml file).

Once the services are up, run the tests from the root of the repo.
`scripts/lore-crate-flags/cargo.py` builds them through the compiler wrapper, as
[running-tests.md](../docs/developing/code-standards/running-tests.md) describes:

```shell
$ python3 scripts/lore-crate-flags/cargo.py test --package lore-integration-tests --features integration_tests
```

This will run *only* the integration tests. Some, those of the replication gRPC service among them,
start their own server and need none of the services above.

#### A Note on Storage

DynamoDB is configured to store everything in memory, so its contents will be wiped whenever the
container is restarted. RustFS has no in-memory mode of its own, so compose mounts its data
directory as `tmpfs` instead — same outcome, the bucket is empty again after a restart, and there is
no bucket to clear out by hand between runs.

If you do want to inspect or clear the bucket while the stack is up, the console on port 9001 works,
as does any S3 client pointed at the endpoint:

```shell
$ AWS_ACCESS_KEY_ID=lorelocal AWS_SECRET_ACCESS_KEY=lorelocal AWS_REGION=us-east-1 \
    aws --endpoint-url http://localhost:9000 s3 rb --force s3://lore-immutable-store-local
```
