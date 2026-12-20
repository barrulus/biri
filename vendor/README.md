# Smithay for Biri

The smithay directory contains the MIT-licensed library sources from
[Smithay 2bfaac3](https://github.com/Smithay/smithay/commit/2bfaac35071c939d093102ccb4edec072c55fe5b)
with the HDR changes from [dividebysandwich/smithay](https://github.com/dividebysandwich/smithay/tree/57c805c8e6d0b34601b07d89053b376905008d8a)
(commits 699fde17 through 57c805c8). The port retains glam matrices and the
newer Wayland dependencies. Examples and other workspace crates are omitted.
The smithay-drm-extras package still uses the original upstream revision.

The compositor integration adapts [dividebysandwich/niri](https://github.com/dividebysandwich/niri/tree/2516a83b)
from c78be2bf through 2516a83b, including contributions from losnoco and kakxem.
Biri uses its existing dispatch, capture, and decoration code.
