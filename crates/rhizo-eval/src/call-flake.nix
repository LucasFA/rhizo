# What a flake evaluates to, with the inputs that its lock file names.
{
  # By name: { inputs, locked, flake, parent }. An input is the name of a node.
  nodes,
  root,
  # The attributes of the source that has the root, and where it is in there.
  rootInfo,
  rootDir,
  # From a locked reference to the attributes of a source.
  fetch,
}:
let
  under = base: dir: if dir == "" then base else "${base}/${dir}";

  results = builtins.mapAttrs (
    name: node:
    let
      inherit (node) locked;
      isRoot = name == root;
      # `path:./sub`, in the source of the flake that has it as an input.
      isRelative =
        !isRoot && locked.type or null == "path" && builtins.substring 0 1 locked.path != "/";
      parent = results.${node.parent};

      sourceInfo =
        if isRoot then
          rootInfo
        else if isRelative then
          parent.sourceInfo
        else
          fetch (removeAttrs locked [ "dir" ]);
      outPath =
        if isRoot then
          under rootInfo.outPath rootDir
        else if isRelative then
          under parent.outPath locked.path
        else
          under sourceInfo.outPath (locked.dir or "");

      flake = import (outPath + "/flake.nix");
      inputs = builtins.mapAttrs (
        input: target:
        if target == null then throw "input '${input}' follows one that does not exist" else results.${target}.result
      ) node.inputs;
      outputs = flake.outputs (inputs // { self = result; });
      result =
        if node.flake then
          outputs
          // sourceInfo
          // {
            inherit
              outPath
              inputs
              outputs
              sourceInfo
              ;
            _type = "flake";
          }
        else
          sourceInfo // { inherit outPath sourceInfo; };
    in
    {
      inherit result outPath sourceInfo;
    }
  ) nodes;
in
results.${root}.result
