# `derivation`: a set for the first output, that also has all of them.
drvAttrs@{
  outputs ? [ "out" ],
  ...
}:
let
  strict = derivationStrict drvAttrs;
  common =
    drvAttrs
    // builtins.listToAttrs all
    // {
      all = map (output: output.value) all;
      inherit drvAttrs;
    };
  all = map (outputName: {
    name = outputName;
    value = common // {
      inherit (strict) drvPath;
      inherit outputName;
      outPath = strict.${outputName};
      type = "derivation";
    };
  }) outputs;
in
(builtins.head all).value
