# Setup

How to build Wasl's engine and use it with your own Google keys. The Android, Windows and Mac apps are free, and you
need none of this to use them. Their source is not in this repository.

## What you need

- [rustup](https://rustup.rs/). It picks up the pinned toolchain in `engine/rust-toolchain.toml`.
- A C compiler (on Windows, the MSVC Build Tools).
- A Google account and your own Google Cloud project (below). Adding a folder needs an account today, even one that
  will also sync with your devices.

## Google Cloud project

Google Drive sync needs an OAuth client from your own Google Cloud project.

1. In the [Google Cloud console](https://console.cloud.google.com/), create a project.
2. Under **APIs & Services → Library**, enable **Google Drive API**.
3. Open **Google Auth Platform** and set up the consent screen: an app name, your support email, audience
   **External**.
4. Under **Data access**, add the scope `https://www.googleapis.com/auth/drive`.
5. Under **Audience**, either stay in **Testing** and add your own address as a test user, or publish to
   **In production**. In Testing, Google ends the sign-in after 7 days. In production without Google's review, Google
   warns that it "hasn't verified this app"; choose **Advanced** to continue with your own app.

## Computer: `wasld` and `wasl`

1. In **Google Auth Platform → Clients**, create a client of type **Desktop app**.
2. Build with its client ID and secret. Google's "secret" for a desktop app is not confidential, but keep it out of
   the repository.

```sh
cd engine
export WASL_GOOGLE_CLIENT_ID=<your client id>
export WASL_GOOGLE_CLIENT_SECRET=<your client secret>
cargo build --release -p wasld --bin wasld -p wasl-cli --bin wasl
```

In PowerShell, set the two values with `$env:WASL_GOOGLE_CLIENT_ID = "<your client id>"` and the same for the
secret. A release build reads them only at build time. The programs are in `engine/target/release`, which is not on
your `PATH`.

3. Start the daemon, sign in (your browser opens), and add a folder:

```sh
./target/release/wasl daemon start
./target/release/wasl account add
./target/release/wasl pair add ~/Documents "My Drive/Documents" --create-drive-folder --method two-way
./target/release/wasl pair preview Documents --start
./target/release/wasl status
```

## Your own Android client

The engine reaches Android through `wasl-ffi` (UniFFI, Kotlin bindings). Your app does the Google sign-in and hands
the engine access tokens through the `TokenSource` interface.

1. Create a client of type **Android** with your app's package name and the SHA-1 of the key that signs it. Create one
   for each key you build with.

```sh
keytool -list -v -keystore ~/.android/debug.keystore -alias androiddebugkey -storepass android
```

   With Google Play services (the Authorization API), the app needs no client ID or secret in its code: Google
   matches the package name and the signature.

2. Build the library with [cargo-ndk](https://github.com/bbqsrc/cargo-ndk) and the Android NDK:

```sh
cd engine
rustup target add aarch64-linux-android x86_64-linux-android
cargo ndk -t arm64-v8a -t x86_64 -P 30 -o <your app>/src/main/jniLibs build --release -p wasl-ffi
```

3. Generate the Kotlin bindings from a build for your computer (`libwasl_mobile.so`, `libwasl_mobile.dylib` or
   `wasl_mobile.dll`):

```sh
cargo build --release -p wasl-ffi
cargo run --release -p wasl-ffi --features bindgen --bin uniffi-bindgen -- \
  generate --library target/release/libwasl_mobile.so --language kotlin --out-dir <your app>/src/main/java
```

### Signing keys

Keep your release key and its password backed up together. Android installs an update only if it is signed with the
same key.

## Troubleshooting

| Symptom | Cause and fix |
|---|---|
| "This build of Wasl has no Google sign-in client" | Build again with `WASL_GOOGLE_CLIENT_ID` and `WASL_GOOGLE_CLIENT_SECRET` set. |
| `DEVELOPER_ERROR (10)` on Android | No Android client matches the app's package name and SHA-1. |
| "Access blocked" at sign-in | The project is in Testing and your address is not a test user. |
| Sync stops after a week | The project is still in Testing. Publish it, then sign in again. |
| Sign-in works but sync says permission is missing | Add the Drive scope, then sign in again. |

To use the apps or the command line, see the [user guide](USER_GUIDE.md).
