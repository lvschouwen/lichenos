#!/bin/sh

. ~/esp/esp-idf/export.sh

pushd meshcore
export FIRMWARE_VERSION=$(grep 'FIRMWARE_VERSION "v' examples/companion_radio/MyMesh.h | cut -d\" -f2)-2025
popd

time idf.py $@