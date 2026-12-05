# GDAL Rust compatibility snapshot

This directory contains the MIT-licensed GDAL Rust bindings from georust/gdal commit
`068ba91b9f13afb208241595736f9a839fe49eb9`, including pre-generated GDAL 3.13 bindings.
The Cargo workspace and optional bundled native GDAL source were omitted. The application
links to the native GDAL library from the existing `gis` environment.

Source: https://github.com/georust/gdal/tree/068ba91b9f13afb208241595736f9a839fe49eb9

Replace this snapshot with the released crate once the published crate supports GDAL 3.13.
