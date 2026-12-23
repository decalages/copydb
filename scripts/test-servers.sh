#!/bin/bash
# Throwaway MySQL and SSH servers for tests/copy.rs. Nothing here touches an
# existing server.
#
#   scripts/test-servers.sh start DIR   then: source DIR/env
#   scripts/test-servers.sh stop DIR
set -euo pipefail
command=${1:?start or stop}; dir=${2:?folder}
source_port=33961 destination_port=33962 ssh_port=33922

stop() {
  for pid_file in "$dir"/*.pid; do
    [ -f "$pid_file" ] && kill "$(cat "$pid_file")" 2>/dev/null || true
  done
}

start_mysql() {
  local name=$1 port=$2
  mysqld --no-defaults --initialize-insecure --datadir="$dir/$name" --log-error="$dir/$name-init.log"
  mysqld --no-defaults --datadir="$dir/$name" --port="$port" --bind-address=127.0.0.1 --mysqlx=OFF \
    --socket="$dir/$name.sock" --pid-file="$dir/$name.pid" --log-error="$dir/$name.log" \
    --innodb-flush-log-at-trx-commit=0 --skip-log-bin "${@:3}" >/dev/null 2>&1 &
  for _ in $(seq 150); do
    mysql --no-defaults -uroot -S "$dir/$name.sock" -e "
      CREATE USER copydb@'%' IDENTIFIED BY 'test-only'; GRANT ALL ON *.* TO copydb@'%'" 2>/dev/null && return
    sleep 0.2
  done
  echo "$name did not start" >&2; tail "$dir/$name.log" >&2; return 1
}

start_ssh() {
  ssh-keygen -q -t ed25519 -N '' -f "$dir/host_key"
  ssh-keygen -q -t ed25519 -N '' -f "$dir/user_key"
  cp "$dir/user_key.pub" "$dir/authorized_keys"
  cat > "$dir/sshd_config" <<EOF
Port $ssh_port
ListenAddress 127.0.0.1
HostKey $dir/host_key
AuthorizedKeysFile $dir/authorized_keys
PidFile $dir/sshd.pid
PasswordAuthentication no
KbdInteractiveAuthentication no
UsePAM no
StrictModes no
EOF
  echo "[127.0.0.1]:$ssh_port $(cut -d' ' -f1,2 "$dir/host_key.pub")" > "$dir/known_hosts"
  printf 'Host copydb-test\n  HostName 127.0.0.1\n  Port %s\n  IdentityFile %s\n  IdentitiesOnly yes\n  UserKnownHostsFile %s\n' \
    "$ssh_port" "$dir/user_key" "$dir/known_hosts" > "$dir/ssh_config"
  # Stands in for ~/.ssh/config.
  mkdir "$dir/bin"
  printf '#!/bin/sh\nexec /usr/bin/ssh -F "%s" "$@"\n' "$dir/ssh_config" > "$dir/bin/ssh"
  chmod +x "$dir/bin/ssh"
  /usr/sbin/sshd -f "$dir/sshd_config" -E "$dir/sshd.log"
}

case $command in
  stop) stop ;;
  start)
    mkdir -p "$dir"; dir=$(cd "$dir" && pwd)
    start_mysql source $source_port & source_job=$!
    start_mysql destination $destination_port --max-allowed-packet=1M & destination_job=$!
    start_ssh
    wait $source_job; wait $destination_job
    cat > "$dir/env" <<EOF
export COPYDB_TEST_SOURCE_PORT=$source_port COPYDB_TEST_DESTINATION_PORT=$destination_port
export COPYDB_TEST_PASSWORD=test-only COPYDB_TEST_SSH_HOST=copydb-test
export PATH="$dir/bin:\$PATH"
EOF
    echo "ready: source $dir/env" ;;
esac
