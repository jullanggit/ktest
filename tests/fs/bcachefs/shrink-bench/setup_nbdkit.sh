#!/usr/bin/env bash

apt update
apt install nbdkit nbdfuse

nbdkit --filter=rate file /dev/vdd rate=1600M burstiness=1 
nbdkit --filter=rate file /dev/vdc rate=1600M burstiness=1 -p 10810 

mkdir -p /tmp/nbdfuse0
mkdir -p /tmp/nbdfuse1
nbdfuse /tmp/nbdfuse0/nbd0 nbd://localhost:10809 &
nbdfuse /tmp/nbdfuse1/nbd1 nbd://localhost:10810 &

sleep 5

losetup /dev/loop10 /tmp/nbdfuse0/nbd0
losetup /dev/loop11 /tmp/nbdfuse1/nbd1
