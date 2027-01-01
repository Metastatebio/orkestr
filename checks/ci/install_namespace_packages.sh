#!/bin/sh
# Installs what the namespace tests need. A download can hang until the job
# ends, so each of the three tries has a time limit.
set -eu

# The AWS runner image has both packages; a hosted runner installs them.
if [ "$(dpkg-query -W -f='${db:Status-Status} ' bubblewrap apparmor 2>/dev/null)" = 'installed installed ' ]; then
  exit 0
fi
for try in 1 2 3; do
  # A try that was cut off may have left a package half configured.
  if sudo timeout --kill-after=10 150 sh -ec '
    dpkg --configure -a
    apt-get -o Acquire::http::Timeout=20 -o Acquire::https::Timeout=20 update
    apt-get -o Acquire::http::Timeout=20 -o Acquire::https::Timeout=20 \
      install --no-install-recommends -y bubblewrap apparmor
  '; then
    exit 0
  fi
  echo "::warning::package install: try $try of 3 failed or took too long"
done
exit 1
