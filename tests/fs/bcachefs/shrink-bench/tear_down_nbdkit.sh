#!/usr/bin/env bash

apt install fuse3

umount /mnt

losetup -d /dev/loop10
losetup -d /dev/loop11

fusermount3 -u /tmp/nbdfuse0
fusermount3 -u /tmp/nbdfuse1

pkill nbdfuse
pkill nbdkit

rm -rf /tmp/nbdfuse0
rm -rf /tmp/nbdfuse1
