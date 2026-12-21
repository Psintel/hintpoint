pkgname=hintpoint
pkgver=0.1.2
pkgrel=1
pkgdesc='Keyboard-driven mouse pointer for Wayland with multi-monitor support'
arch=('x86_64' 'aarch64')
url='https://github.com/Psintel/hintpoint'
license=('GPL-3.0-only')
depends=('gcc-libs' 'libxkbcommon')
makedepends=('cargo')
source=("$pkgname-$pkgver.tar.gz::https://github.com/Psintel/hintpoint/archive/refs/tags/$pkgver.tar.gz")
sha256sums=('8106285e2ad97396c2cf5639e327ba2f48a68d29a8c907db77c8b5b1d9a96af0 ')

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
