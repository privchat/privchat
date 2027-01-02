#!/usr/bin/env bash
# Run from the server root with prebuilt File/Logic and two disposable migrated
# PostgreSQL databases. Only the object store and test CA are created here.
set -euo pipefail
: "${PRIVCHAT_TEST_DATABASE_URL:?set the disposable application database URL}"
: "${PRIVCHAT_TEST_DIRECTORY_URL:?set the disposable directory database URL}"
: "${PRIVCHAT_TEST_BIN_DIR:?set the directory containing privchat-logic and privchat-file}"
for binary in privchat-logic privchat-file; do
    test -x "$PRIVCHAT_TEST_BIN_DIR/$binary" || { echo "missing $binary" >&2; exit 1; }
done
umask 077
job=$(mktemp -d)
cleanup() {
    if [[ -n "${pid:-}" ]]; then
        kill "$pid" 2>/dev/null || true
        wait "$pid" || true
    fi
    rm -rf -- "$job"
}
trap cleanup EXIT
export MINIO_ROOT_USER=privchatfixture
MINIO_ROOT_PASSWORD=$(openssl rand -hex 24)
export MINIO_ROOT_PASSWORD
export PRIVCHAT_S3_LIVE_ACCESS_KEY="$MINIO_ROOT_USER" PRIVCHAT_S3_LIVE_SECRET_KEY="$MINIO_ROOT_PASSWORD"
export PRIVCHAT_S3_LIVE_BUCKET=independent-file
read -r api console < <(python3 - <<'PY'
import socket
a, b = socket.socket(), socket.socket()
for listener in (a, b):
    listener.bind(("127.0.0.1", 0))
print(a.getsockname()[1], b.getsockname()[1])
PY
)
export PRIVCHAT_S3_LIVE_ENDPOINT="https://127.0.0.1:$api"
certs="$job/certs"
mkdir "$certs"
export PRIVCHAT_S3_LIVE_CA="$certs/ca.pem"
openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj '/CN=fixture' \
    -keyout "$certs/ca.key" -out "$certs/ca.pem" 2>"$job/openssl.log"
openssl req -newkey rsa:2048 -nodes -subj '/CN=127.0.0.1' \
    -keyout "$certs/private.key" -out "$certs/server.csr" 2>>"$job/openssl.log"
echo 'subjectAltName=IP:127.0.0.1' > "$certs/ext"
openssl x509 -req -in "$certs/server.csr" -CA "$certs/ca.pem" -CAkey "$certs/ca.key" \
    -CAcreateserial -days 1 -extfile "$certs/ext" -out "$certs/public.crt"
minio server --certs-dir "$certs" "$job/volume" --address "127.0.0.1:$api" \
    --console-address "127.0.0.1:$console" >"$job/minio.log" 2>&1 &
pid=$!
for _ in {1..40}; do
    kill -0 "$pid"
    curl --cacert "$PRIVCHAT_S3_LIVE_CA" -fs "$PRIVCHAT_S3_LIVE_ENDPOINT/minio/health/ready" >/dev/null && break
    sleep .25
done
curl --cacert "$PRIVCHAT_S3_LIVE_CA" -fsS --aws-sigv4 "aws:amz:us-east-1:s3" \
    --user "$MINIO_ROOT_USER:$MINIO_ROOT_PASSWORD" -X PUT "$PRIVCHAT_S3_LIVE_ENDPOINT/$PRIVCHAT_S3_LIVE_BUCKET"
cargo test --locked -p privchat --test resumable_upload_e2e_test \
    file_listener::independent_s3_upload_and_recovery -- --exact --ignored
