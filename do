#!/bin/sh

if [[ -z "$MESHCORE_VARIANT" ]]; then
  export MESHCORE_VARIANT='WHY2025_badge_companion_radio_internal_'
else
  export MESHCORE_VARIANT="WHY2025_badge_companion_radio_${MESHCORE_VARIANT}_"
fi

pushd meshcore
  export MESHCORE_VERSION=$(grep 'FIRMWARE_VERSION "v' examples/companion_radio/MyMesh.h | cut -d\" -f2)-why-$(git rev-parse --short HEAD)
  FIRMWARE_BUILD_DATE=$(date '+%F')
popd

echo -e "\033[94m\033[1m[MeshCore UI]\033[0m \033[96mBuilding hosted MeshCore version $MESHCORE_VERSION variant $MESHCORE_VARIANT\033[0m\n"

export PLATFORMIO_BUILD_FLAGS="${PLATFORMIO_BUILD_FLAGS} -DFIRMWARE_BUILD_DATE='\"${FIRMWARE_BUILD_DATE}\"' -DFIRMWARE_VERSION='\"${MESHCORE_VERSION}\"'"

. ~/esp/esp-idf/export.sh
idf.py $@