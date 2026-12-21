# What only omniput needs.
{ pkgs }:
{
  # protoc, for prost-build.
  nativeBuildInputs = [ pkgs.protobuf ];
}
