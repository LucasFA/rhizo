# A package's build, which only writes down its environment (see `develop.sh`).
script: package:
let
  attrs = package.drvAttrs or (throw "this is not a package");
  # What the outputs have to be like; they are something else now.
  checks = [
    "allowedReferences" "allowedRequisites" "disallowedReferences" "disallowedRequisites"
    "outputChecks" "outputHash" "outputHashAlgo" "outputHashMode" "__contentAddressed" "__impure"
  ];
in
if baseNameOf (toString attrs.builder) != "bash" then
  throw "this only works for packages that are built with 'bash', not with '${toString attrs.builder}'"
else
  derivation (removeAttrs attrs checks // {
    name = "${package.name}-env";
    args = [ (builtins.toFile "develop.sh" script) ];
  })
