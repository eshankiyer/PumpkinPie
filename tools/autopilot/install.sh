#!/usr/bin/env bash
# Installs the PumpkinPie autopilot on this machine. Run with sudo from a clone of the repo:
#   sudo bash tools/autopilot/install.sh
# Safe to re-run: it updates the installed supervisor and leaves config, credentials and state alone.
# It does NOT sign in to Claude, add the GitHub deploy key, accept the Minecraft EULA, or start
# the loop. Those are yours: see README.md.
set -euo pipefail
[ "$(id -u)" = 0 ] || { echo "run with sudo" >&2; exit 1; }
SRC="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT=/srv/pumpkinpie; ETC=/etc/pumpkinpie-autopilot; OPT=/opt/pumpkinpie-autopilot
cd /   # sudo -u below must not inherit a working directory the service users cannot read
ORIGIN_HTTPS="${ORIGIN_HTTPS:-https://github.com/eshankiyer/PumpkinPie.git}"
ORIGIN_SSH="${ORIGIN_SSH:-git@github.com:eshankiyer/PumpkinPie.git}"

echo "==> packages"
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq git build-essential pkg-config libssl-dev clang cmake python3 curl jq unzip ripgrep \
  openjdk-25-jre-headless >/dev/null

echo "==> users"
getent group pp >/dev/null || groupadd --system pp
for u in ppbot ppwork; do
  id $u >/dev/null 2>&1 || useradd --system --create-home --home-dir /var/lib/$u --shell /bin/bash -g pp $u
done
# The supervisor may become the worker; never the other way round, and neither may become root.
groupadd -f --system ppwork; usermod -aG ppwork ppwork   # only the worker reads the Claude credential
echo 'ppbot ALL=(ppwork) NOPASSWD: ALL' >/etc/sudoers.d/pumpkinpie-autopilot
chmod 440 /etc/sudoers.d/pumpkinpie-autopilot; visudo -cq

echo "==> directories"
install -d -o ppbot -g pp -m 2775 $ROOT $ROOT/wt $ROOT/state $ROOT/targets $ROOT/oracle $ROOT/vanilla-src
install -d -o root -g pp -m 750 $ETC
git config --system --get-all safe.directory | grep -qx '*' || git config --system --add safe.directory '*'

echo "==> supervisor files -> $OPT (root-owned; agents cannot edit their own judge)"
install -d -m 755 $OPT $OPT/prompts
install -m 755 "$SRC"/autopilot.py "$SRC"/muse.py "$SRC"/gate.sh "$SRC"/run-claude.sh "$SRC"/usage-probe.sh $OPT/
install -m 644 "$SRC"/claude-settings.json "$SRC"/claude-review-settings.json $OPT/
install -m 644 "$SRC"/prompts/*.md $OPT/prompts/
install -m 755 "$SRC"/pumpkinpie-autopilot /usr/local/bin/pumpkinpie-autopilot
install -m 644 "$SRC"/systemd/*.service /etc/systemd/system/
[ -f $ETC/config.env ] || install -o root -g pp -m 640 "$SRC"/config.example.env $ETC/config.env
[ -f $ETC/claude.env ] || install -o root -g pp -m 640 /dev/null $ETC/claude.env
chown root:ppwork $ETC/claude.env; chmod 640 $ETC/claude.env

echo "==> Muse's runner -> /opt/muse-coder (shared by every autopilot on this machine; root-owned)"
install -d -m 755 /opt/muse-coder
install -m 755 "$SRC"/muse/muse-run /opt/muse-coder/
install -m 644 "$SRC"/muse/result.py "$SRC"/muse/opencode.json "$SRC"/muse/agent-rw.md "$SRC"/muse/agent-ro.md "$SRC"/muse/package.json /opt/muse-coder/
[ -f /opt/muse-coder/lock ] || install -m 644 /dev/null /opt/muse-coder/lock
if [ ! -x /opt/muse-coder/node_modules/.bin/opencode ]; then
  apt-get install -y -qq bubblewrap npm >/dev/null; (cd /opt/muse-coder && npm install --no-audit --no-fund >/dev/null)
fi

echo "==> push key (public half goes on GitHub as a write deploy key)"
if [ ! -f $ETC/deploy_key ]; then
  ssh-keygen -q -t ed25519 -N '' -C "pumpkinpie-autopilot@$(hostname)" -f $ETC/deploy_key
  chown ppbot:pp $ETC/deploy_key; chmod 600 $ETC/deploy_key; chmod 644 $ETC/deploy_key.pub
fi

echo "==> repository"
if [ ! -d $ROOT/repo/.git ]; then
  sudo -u ppbot -H bash -c "umask 002; git init -q $ROOT/repo && cd $ROOT/repo &&
    git config core.sharedRepository group &&
    git remote add origin $ORIGIN_HTTPS && git remote set-url --push origin $ORIGIN_SSH &&
    git config remote.origin.fetch '+refs/heads/master:refs/remotes/origin/master' &&
    git config --add remote.origin.fetch '+refs/heads/autopilot:refs/remotes/origin/autopilot' &&
    git config core.sshCommand 'ssh -i $ETC/deploy_key -o IdentitiesOnly=yes -o StrictHostKeyChecking=accept-new' &&
    git fetch -q origin && git checkout -q --detach origin/master"
  chmod -R g+rwX $ROOT/repo; find $ROOT/repo -type d -exec chmod g+s {} +
fi
for u in ppbot ppwork; do
  sudo -u $u -H git config --global user.name "PumpkinPie Autopilot"
  sudo -u $u -H git config --global user.email "pumpkinpie-autopilot@users.noreply.github.com"
  sudo -u $u -H git config --global core.sharedRepository group
done

echo "==> Rust toolchains for the worker"
sudo -u ppwork -H bash -c 'command -v ~/.cargo/bin/rustup >/dev/null || curl -fsSL https://sh.rustup.rs | sh -s -- -y -q --default-toolchain stable --profile minimal >/dev/null
  source ~/.cargo/env; rustup -q toolchain install stable nightly-2026-03-21 --profile minimal >/dev/null 2>&1
  rustup -q component add rustfmt clippy rust-src >/dev/null 2>&1; rustc --version'

echo "==> Claude Code for the worker"
sudo -u ppwork -H bash -c 'test -x ~/.local/bin/claude || curl -fsSL https://claude.ai/install.sh | bash >/dev/null 2>&1; ~/.local/bin/claude --version'

systemctl daemon-reload
echo
echo "Installed. Nothing is running yet. Next: pumpkinpie-autopilot doctor"
