# Tauri Android Toolchain Manager

Application Tauri Windows qui prepare un dossier choisi pour compiler des applications Tauri Android.

## Principe

L'application ne modifie pas tes projets Tauri. Elle installe les dependances dans le dossier que tu choisis:

- Node.js
- JDK 17
- Rust / Cargo / rustup
- Android SDK command line tools
- Android platform-tools
- Android platform android-36
- Android build-tools 35.0.0
- Android NDK 27

Elle genere aussi:

- `env.cmd`
- `init-tauri-android.cmd`
- `build-tauri-android.cmd`
- `README_TOOLCHAIN.txt`

## Utilisation

1. Lance l'application.
2. Clique sur `Parcourir`.
3. Choisis le dossier qui contiendra la toolchain.
4. Clique sur `Verifier`.
5. Clique sur `Telecharger`.
6. Va dans l'ecran `Builder`.
7. Choisis le dossier de toolchain, le dossier du projet Tauri et le dossier de sortie.
8. Clique sur `Builder APK/AAB`.

Une fois le dossier pret, tu peux builder une app Tauri Android avec:

```bat
C:\chemin\vers\toolchain\build-tauri-android.cmd "C:\chemin\vers\application-tauri"
```

Depuis l'interface, le build copie automatiquement les fichiers `.apk` et `.aab` trouves dans:

```text
src-tauri\gen\android\app\build\outputs
```

vers le dossier de sortie choisi.

## Sorties du build

Executable direct:

```text
src-tauri\target\release\tauri_android_toolchain_manager.exe
```

Installateurs:

```text
src-tauri\target\release\bundle\msi\
src-tauri\target\release\bundle\nsis\
```

## Note Windows

Pour certains projets Rust/Tauri, Windows peut aussi demander les outils C++ Microsoft Build Tools. Ce composant n'est pas portable de facon propre dans un dossier local, donc l'application garde la toolchain Android locale mais ne force pas une installation globale de Visual Studio Build Tools.
