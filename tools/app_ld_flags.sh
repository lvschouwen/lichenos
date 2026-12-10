# RUSTFLAGS for an app linked with a generated script (#826). Cargo tracks RUSTFLAGS but not the script behind a -T path, so
# a moved link address kept the old ELF. The script's hash rides along as an otherwise unused --cfg: new content, new flags,
# a relink. (The SDK-style crates get the same through their build.rs rerun-if-changed on LICHEN_APP_LD.)
app_ld_flags() { # script
  printf '%s' "-C link-arg=-T$1 --cfg lichen_ld=\"$(sha256sum < "$1" | cut -c1-16)\""
}
