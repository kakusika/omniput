# Debugging Vulkan: the validation layers and vulkaninfo and friends.
{ pkgs }:
{
  packages = with pkgs; [
    vulkan-validation-layers
    vulkan-tools
  ];
  env.VK_LAYER_PATH = "${pkgs.vulkan-validation-layers}/share/vulkan/explicit_layer.d";
}
