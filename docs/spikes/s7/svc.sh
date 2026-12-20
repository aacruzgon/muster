#!/bin/sh
# s7 scratch (muster-196, the S7 search spike): SurrealDB 4.0.1 and musterd for a dataset, each in
# its own transient user unit at Nice=10: n4 on 127.0.0.1:21971/21972, k100 on 21973/21974.
# Never 7070/8000. MEMMAX caps SurrealDB's unit (default no limit).
#   svc.sh surreal DATASET | migrate DATASET BIN | musterd DATASET BIN | down DATASET | peak DATASET
set -eu
S=$HOME/scratch/s7; SURREAL=$HOME/.local/opt/surreal-4.0.1/surreal
D=$2; R=$S/$D
case "$D" in n4) PS=21971; PM=21972;; k100) PS=21973; PM=21974;; *) echo "dataset?"; exit 2;; esac
case "$1" in
surreal)
  systemd-run --user --quiet --collect --unit=s7-surreal-$D -p Nice=10 -p MemoryMax=${MEMMAX:-infinity} -p StandardOutput=append:$R/surreal.log -p StandardError=append:$R/surreal.log \
    /bin/sh -c "SURREAL_USER=root SURREAL_PASS=\$(cat $R/cfg/root.pass) exec $SURREAL start --bind 127.0.0.1:$PS --no-defaults --log warn --deny-net --deny-scripting --deny-arbitrary-query=guest,record --deny-http=mcp,graphql,gql,key,signup,api,bucket 'surrealkv://$R/data/surreal?sync=every&block_cache_capacity=134217728&max_memtable_size=67108864'"
  for i in $(seq 600); do curl -sf http://127.0.0.1:$PS/health >/dev/null && break; sleep 0.5; done; echo surreal $D up;;
migrate)
  systemd-run --user --wait --pipe --collect --quiet --unit=s7-migrate-$D -p Nice=10 -p "TemporaryFileSystem=/run/user/$(id -u)" \
    --setenv=HOME=$R/home --setenv=XDG_RUNTIME_DIR=$R/run --setenv=MUSTER_SURREAL_BIN=$SURREAL --setenv=CREDENTIALS_DIRECTORY=$R/cfg -- \
    $S/bin/$3 --config $R/cfg/musterd.toml admin migrate;;
musterd)
  systemd-run --user --quiet --collect --unit=s7-musterd-$D -p Nice=10 -p "LoadCredential=musterd.pass:$R/cfg/musterd.pass" \
    -p StandardOutput=append:$R/musterd.log -p StandardError=append:$R/musterd.log \
    --setenv=HOME=$R/home --setenv=XDG_RUNTIME_DIR=$R/run -- $S/bin/$3 --config $R/cfg/musterd.toml serve
  for i in $(seq 120); do curl -sf http://127.0.0.1:$PM/readyz >/dev/null 2>&1 && break; sleep 0.5; done; echo musterd $D up;;
peak)
  systemctl --user show s7-surreal-$D -p MemoryCurrent -p MemoryPeak;;
down)
  for u in s7-musterd-$D s7-surreal-$D; do systemctl --user is-active -q $u && systemctl --user stop $u || true; done; echo stopped $D;;
esac
