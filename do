#!/bin/sh

pushd misc
  magick bootscreen.xcf -layers merge png:- | ./bootscreenmaker.py > ../badgevms/bootscreen.h
popd

echo -e "\033[94m\033[1m[BadgeVMS]\033[0m \033[96mThe bootscreen is "$(tr -cd , < badgevms/bootscreen.h | wc -c)" bytes\033[0m\n"

pushd meshcore
  export MESHCORE_VERSION=$(grep 'FIRMWARE_VERSION "v' examples/companion_radio/MyMesh.h | cut -d\" -f2)-why-$(git rev-parse --short HEAD)
  FIRMWARE_BUILD_DATE=$(date '+%F')
popd

echo -e "\033[94m\033[1m[MeshCore]\033[0m \033[96mBuilding hosted MeshCore version $MESHCORE_VERSION\033[0m\n"

export PLATFORMIO_BUILD_FLAGS="${PLATFORMIO_BUILD_FLAGS} -DFIRMWARE_BUILD_DATE='\"${FIRMWARE_BUILD_DATE}\"' -DFIRMWARE_VERSION='\"${MESHCORE_VERSION}\"'"

. ~/esp/esp-idf/export.sh
idf.py $@