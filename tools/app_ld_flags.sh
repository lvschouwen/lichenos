# RUSTFLAGS for an app linked with a generated script (#826). Cargo tracks RUSTFLAGS but not the script behind a -T path, so
# a moved link address kept the old ELF. The script's hash rides along as an otherwise unused --cfg: new content, new flags,
# a relink. (The SDK-style crates get the same through their build.rs rerun-if-changed on LICHEN_APP_LD.)
app_ld_flags() { # script
  printf '%s' "$WORDS -C link-arg=-T$1 --cfg lichen_ld=\"$(sha256sum < "$1" | cut -c1-16)\""
}
# For every image of the P4 but the probes: it loads and stores a word at any address itself (#976, proved on the badge by
# check-a's `words` rows), so a number that lies off a multiple of its size takes one instruction and not one for each byte,
# which is 10 KB of the kernel's cold code. Not for the C6: its cores have an erratum there. RUSTFLAGS in the environment
# replaces the flags of a .cargo/config.toml, so a build that needs those names them itself.
WORDS='-C target-feature=+unaligned-scalar-mem'
