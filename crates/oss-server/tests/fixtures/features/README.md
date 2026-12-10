`foundation.voice-menu-1.0.0.feature.zip` and its `.sig`: the official voice
menu bundle as the Foundation website publishes it (subspace-foundation/website#71,
built from its pinned sources), signed with the Foundation's feature-signing
key. `tests/features_default_key.rs` installs it with the
zone's default `[Features] Keys`. Both files are public; the `.sig` holds
only the public key and the signature.
