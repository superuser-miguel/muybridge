project(
  'muybridge',
  version: '0.1.0',
  license: 'GPL-3.0-or-later',
  meson_version: '>= 0.59.0',
)

# Sanity-check the runtime libs are present (cargo does the actual linking).
dependency('gtk4', version: '>= 4.12')
dependency('libadwaita-1', version: '>= 1.4')

gnome = import('gnome')

# Profile -> identity (house rule, vault "Flatpak dev builds - house rules").
# A development build carries its own app id so it installs BESIDE the released
# Muybridge, with its own data dir, and can never replace the hosted install.
# Only the app id gains the suffix: the gresource prefix stays on the base id.
base_id = 'io.github.superuser_miguel.Muybridge'
profile = get_option('profile')
if profile == 'development'
  application_id = base_id + '.Devel'
  app_name = 'Muybridge (Devel)'
  cargo_profile = 'debug'
else
  application_id = base_id
  app_name = 'Muybridge'
  cargo_profile = 'release'
endif

prefix = get_option('prefix')
bindir = prefix / get_option('bindir')
datadir = prefix / get_option('datadir')
pkgdatadir = datadir / meson.project_name()

# ---------------------------------------------------------------- Blueprint
# .blp is the source of truth; compile to .ui in the build tree (never commit
# the generated XML).
blueprint_compiler = find_program('blueprint-compiler')

blueprints = custom_target(
  'blueprints',
  input: files('src/ui/window.blp'),
  output: 'window.ui',
  command: [
    blueprint_compiler, 'batch-compile',
    '@OUTDIR@',
    meson.current_source_dir() / 'src' / 'ui',
    '@INPUT@',
  ],
)

# ---------------------------------------------------------------- GResource
gnome.compile_resources(
  'muybridge',
  'data/muybridge.gresource.xml',
  gresource_bundle: true,
  dependencies: blueprints,
  source_dir: meson.current_build_dir(),
  install: true,
  install_dir: pkgdatadir,
)

# ---------------------------------------------------------------- Desktop file
# The desktop entry and the metainfo are templated on the app id and name, so a
# development build is "Muybridge (Devel)" in the app grid and never collides
# with the released app's files.
id_conf = configuration_data()
id_conf.set('app_id', application_id)
id_conf.set('app_name', app_name)

configure_file(
  input: 'data/' + base_id + '.desktop.in',
  output: application_id + '.desktop',
  configuration: id_conf,
  install: true,
  install_dir: datadir / 'applications',
)

# ---------------------------------------------------------------- Icon
# Development builds get the grey tile with the construction-stripe band, so
# the two can never be mistaken for each other. Installed under the app id
# either way, which is where the desktop entry and AppStream look for it.
app_icon = profile == 'development' ? base_id + '.Devel.svg' : base_id + '.svg'
install_data(
  'data/icons/hicolor/scalable/apps' / app_icon,
  install_dir: datadir / 'icons' / 'hicolor' / 'scalable' / 'apps',
  rename: application_id + '.svg',
)

# ---------------------------------------------------------------- AppStream
metainfo_file = configure_file(
  input: 'data/' + base_id + '.metainfo.xml.in',
  output: application_id + '.metainfo.xml',
  configuration: id_conf,
  install: true,
  install_dir: datadir / 'metainfo',
)

# Validate the metainfo at test time when a validator is available (offline so
# CI/Flatpak builds don't reach the network for screenshot URLs).
appstreamcli = find_program('appstreamcli', required: false)
if appstreamcli.found()
  test(
    'metainfo-validate',
    appstreamcli,
    args: ['validate', '--no-net', '--explain', metainfo_file],
  )
endif

# ---------------------------------------------------------------- Cargo build
cargo = find_program('cargo')
cargo_build = find_program('build-aux/cargo-build.sh')

custom_target(
  'cargo-build',
  build_by_default: true,
  build_always_stale: true,
  output: meson.project_name(),
  console: true,
  install: true,
  install_dir: bindir,
  command: [
    cargo_build,
    cargo.full_path(),
    meson.current_source_dir() / 'Cargo.toml',
    meson.current_build_dir() / 'cargo-target',
    cargo_profile,
    meson.project_name(),
    '@OUTPUT@',
    application_id,
    pkgdatadir,
    meson.project_version(),
    profile,
  ],
)

# The engine crate's tests are the command contract; run them with `meson test`.
test(
  'cargo-test',
  cargo,
  args: [
    'test',
    '--manifest-path', meson.current_source_dir() / 'Cargo.toml',
    '--target-dir', meson.current_build_dir() / 'cargo-target',
  ],
  timeout: 300,
)

gnome.post_install(
  gtk_update_icon_cache: true,
  update_desktop_database: true,
)
