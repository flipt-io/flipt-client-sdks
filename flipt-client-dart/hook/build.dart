// hook/build.dart
import 'dart:io';

import 'package:code_assets/code_assets.dart';
import 'package:hooks/hooks.dart';

void main(List<String> args) async {
  await build(args, (input, output) async {
    if (!input.config.buildCodeAssets) return;

    final code = input.config.code;
    final os = code.targetOS;
    final arch = code.targetArchitecture;

    void addAsset(LinkMode linkMode, [Uri? file]) {
      output.assets.code.add(
        CodeAsset(
          package: input.packageName,
          name: 'ffi/bindings.dart',
          linkMode: linkMode,
          file: file,
        ),
      );
    }

    // iOS ships a static library, still linked by the podspec.
    if (os == OS.iOS) {
      addAsset(LookupInProcess());
      return;
    }

    final (path, required) = switch ((os, arch)) {
      (OS.android, Architecture.arm64) => (
        'ffi/android/arm64-v8a/libfliptengine.so',
        true,
      ),
      (OS.android, Architecture.arm) => (
        'ffi/android/armeabi-v7a/libfliptengine.so',
        true,
      ),
      // Local testing only, not published.
      (OS.linux, Architecture.x64) => (
        'native/linux_x86_64/libfliptengine.so',
        false,
      ),
      (OS.linux, Architecture.arm64) => (
        'native/linux_aarch64/libfliptengine.so',
        false,
      ),
      // Skip rather than fail: Flutter builds Android x64 by default, but the
      // engine is not packaged for x86_64 Android.
      (OS.android, _) => (null, false),
      // Other platforms are not published either.
      _ => (null, false),
    };
    if (path == null) return;

    final lib = input.packageRoot.resolve(path);
    if (!File.fromUri(lib).existsSync()) {
      // Desktop testing binaries are not published. Skipping lets consumers
      // run host tests that do not use the engine.
      if (!required) return;
      throw StateError('Missing engine binary: ${lib.toFilePath()}');
    }

    // Load local Linux test binaries in place. Bundling them through native
    // assets makes the VM copy and unload the library, which crashes on exit
    // when a test spawns a child Dart process.
    addAsset(
      os == OS.linux
          ? DynamicLoadingSystem(Uri.file(lib.toFilePath()))
          : DynamicLoadingBundled(),
      os == OS.linux ? null : lib,
    );
    output.dependencies.add(lib);
  });
}
