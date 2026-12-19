pkgname=hintpoint
pkgver=0.1.2
pkgrel=1
pkgdesc='Keyboard-driven mouse pointer for Wayland with multi-monitor support'
arch=('x86_64' 'aarch64')
url='https://github.com/Psintel/hintpoint'
license=('GPL-3.0-only')
depends=('gcc-libs' 'libxkbcommon')
makedepends=('cargo')
source=("$pkgname-$pkgver.tar.gz::https://github.com/Psintel/hintpoint/archive/refs/tags/v$pkgver.tar.gz")
sha256sums=('af54302b4e502153380d46d242d6ab2cc7726c7c63244c250a3dae6b2085462e')

# Local checkouts have no tarball to verify; release uploads should fill the
# checksum with `updpkgsums`.
build() {
    cd "$srcdir/$pkgname-$pkgver"
    export CARGO_TARGET_DIR="$srcdir/target"
    cargo build --release --locked
}

check() {
    cd "$srcdir/$pkgname-$pkgver"
    export CARGO_TARGET_DIR="$srcdir/target"
    cargo test --release --locked
}

package() {
    cd "$srcdir/$pkgname-$pkgver"
    export CARGO_TARGET_DIR="$srcdir/target"
    install -Dm755 "$srcdir/target/release/hintpoint" "$pkgdir/usr/bin/hintpoint"
    install -Dm755 "$srcdir/target/release/hintpoint-active-window" "$pkgdir/usr/bin/hintpoint-active-window"
    install -Dm644 README.md "$pkgdir/usr/share/doc/$pkgname/README.md"
    install -Dm644 LICENSE "$pkgdir/usr/share/licenses/$pkgname/LICENSE"
}
