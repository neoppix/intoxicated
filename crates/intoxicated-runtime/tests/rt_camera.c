// Run with sh crates/intoxicated-runtime/tests/rt_camera.sh on a Vulkan host.
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <vulkan/vulkan.h>
#define ok(x)                                                                  \
  do {                                                                         \
    VkResult res = (x);                                                        \
    if (res) {                                                                 \
      fprintf(stderr, "line %d rc %d\n", __LINE__, res);                       \
      exit(1);                                                                 \
    }                                                                          \
  } while (0)
static const uint32_t shader[] = {
#include "fit.inc"
};
// Exercise the real FIT shader without a game, window or account.
// Keep the camera and projection exact so errors can be checked numerically.
int main() {
  VkInstance inst;
  VkInstanceCreateInfo ci = {.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO};
  ok(vkCreateInstance(&ci, 0, &inst));
  VkPhysicalDevice gpu[16];
  uint32_t count = 16;
  ok(vkEnumeratePhysicalDevices(inst, &count, gpu));
  if (!count)
    return 1;
  VkPhysicalDeviceProperties props;
  vkGetPhysicalDeviceProperties(gpu[0], &props);
  puts(props.deviceName);
  VkQueueFamilyProperties queues[64];
  count = 64;
  vkGetPhysicalDeviceQueueFamilyProperties(gpu[0], &count, queues);
  uint32_t q = 0;
  while (q < count && !(queues[q].queueFlags & VK_QUEUE_COMPUTE_BIT))
    q++;
  if (q == count) return 1;
  float pr = 1;
  VkDeviceQueueCreateInfo qc = {.sType =
                                    VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
                                .queueFamilyIndex = q,
                                .queueCount = 1,
                                .pQueuePriorities = &pr};
  VkDeviceCreateInfo dc = {.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
                           .queueCreateInfoCount = 1,
                           .pQueueCreateInfos = &qc};
  VkDevice dev;
  ok(vkCreateDevice(gpu[0], &dc, 0, &dev));
  VkQueue queue;
  vkGetDeviceQueue(dev, q, 0, &queue);
  VkDescriptorSetLayoutBinding bs[2] = {
      {0, VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, 1, VK_SHADER_STAGE_COMPUTE_BIT, 0},
      {6, VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, 1, VK_SHADER_STAGE_COMPUTE_BIT,
       0}};
  VkDescriptorSetLayoutCreateInfo sc = {
      .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO,
      .bindingCount = 2,
      .pBindings = bs};
  VkDescriptorSetLayout layout;
  ok(vkCreateDescriptorSetLayout(dev, &sc, 0, &layout));
  VkDescriptorPoolSize ps = {VK_DESCRIPTOR_TYPE_STORAGE_BUFFER, 2};
  VkDescriptorPoolCreateInfo pc = {
      .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO,
      .maxSets = 1,
      .poolSizeCount = 1,
      .pPoolSizes = &ps};
  VkDescriptorPool pool;
  ok(vkCreateDescriptorPool(dev, &pc, 0, &pool));
  VkDescriptorSetAllocateInfo sa = {
      .sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO,
      .descriptorPool = pool,
      .descriptorSetCount = 1,
      .pSetLayouts = &layout};
  VkDescriptorSet set;
  ok(vkAllocateDescriptorSets(dev, &sa, &set));
  VkPhysicalDeviceMemoryProperties mp;
  vkGetPhysicalDeviceMemoryProperties(gpu[0], &mp);
  void *ptr[2];
  VkDeviceSize sizes[] = {96 * 60000, 512};
  for (int i = 0; i < 2; i++) {
    VkBufferCreateInfo bc = {.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
                             .size = sizes[i],
                             .usage = VK_BUFFER_USAGE_STORAGE_BUFFER_BIT};
    VkBuffer buf;
    ok(vkCreateBuffer(dev, &bc, 0, &buf));
    VkMemoryRequirements mr;
    vkGetBufferMemoryRequirements(dev, buf, &mr);
    unsigned t = 0;
    while (t < mp.memoryTypeCount &&
           (!(mr.memoryTypeBits & (1u << t)) ||
            (mp.memoryTypes[t].propertyFlags & 6) != 6))
      t++;
    if (t == mp.memoryTypeCount) return 1;
    VkMemoryAllocateInfo ma = {.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
                               .allocationSize = mr.size,
                               .memoryTypeIndex = t};
    VkDeviceMemory mem;
    ok(vkAllocateMemory(dev, &ma, 0, &mem));
    ok(vkBindBufferMemory(dev, buf, mem, 0));
    ok(vkMapMemory(dev, mem, 0, mr.size, 0, &ptr[i]));
    memset(ptr[i], 0, sizes[i]);
    VkDescriptorBufferInfo bi = {buf, 0, sizes[i]};
    VkWriteDescriptorSet wr = {.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
                               .dstSet = set,
                               .dstBinding = bs[i].binding,
                               .descriptorCount = 1,
                               .descriptorType =
                                   VK_DESCRIPTOR_TYPE_STORAGE_BUFFER,
                               .pBufferInfo = &bi};
    vkUpdateDescriptorSets(dev, 1, &wr, 0, 0);
  }
  VkPushConstantRange range = {VK_SHADER_STAGE_COMPUTE_BIT, 0, 48};
  VkPipelineLayoutCreateInfo lc = {
      .sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
      .setLayoutCount = 1,
      .pSetLayouts = &layout,
      .pushConstantRangeCount = 1,
      .pPushConstantRanges = &range};
  VkPipelineLayout pl;
  ok(vkCreatePipelineLayout(dev, &lc, 0, &pl));
  VkShaderModuleCreateInfo mc = {
      .sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
      .codeSize = sizeof(shader),
      .pCode = shader};
  VkShaderModule mod;
  ok(vkCreateShaderModule(dev, &mc, 0, &mod));
  VkComputePipelineCreateInfo cc = {
      .sType = VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO,
      .stage = {.sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
                .stage = VK_SHADER_STAGE_COMPUTE_BIT,
                .module = mod,
                .pName = "main"},
      .layout = pl};
  VkPipeline pipe;
  ok(vkCreateComputePipelines(dev, 0, 1, &cc, 0, &pipe));
  VkCommandPoolCreateInfo cp = {.sType =
                                    VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
                                .queueFamilyIndex = q};
  VkCommandPool cmdpool;
  ok(vkCreateCommandPool(dev, &cp, 0, &cmdpool));
  // Frame 1 starts with 24,000 terrain vertices without camera vectors.
  // Frame 2 used to pick only the first corner of every triangle.
  // The planar geometry makes a position-only camera fit ambiguous.
  int fail = 0;
  // Then two sparse turns, no geometry, an invalid projection and recovery.
  const unsigned counts[] = {30000, 30000, 54000, 30000, 6, 3, 0, 3, 30000};
  for (int pass = 0; pass < 9; pass++) {
    unsigned n = counts[pass];
    float angle = pass * 0.25f, co = cosf(angle), si = sinf(angle);
    for (int i = 0; i < n; i++) {
      float *v = (float *)ptr[0] + 24 * i;
      float x = i % 3 == 0   ? -5
                : i % 3 == 1 ? 5
                             : 0,
            y = i % 3 == 2 ? 4 : -4, z = 10;
      v[0] = co * x - si * z;
      v[1] = -y;
      v[2] = 0.1;
      v[3] = pass == 7 ? 2 * z : si * x + co * z;
      v[8] = -x;
      v[9] = -y;
      v[10] = -z;
      v[12] = x + pass;
      v[13] = y;
      v[14] = z;
      v[15] = pass == 1 && i < 24000 ? 4 : 1;
    }
    memset(ptr[1], 0, 16);
    VkCommandBufferAllocateInfo ca = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
        .commandPool = cmdpool,
        .commandBufferCount = 1};
    VkCommandBuffer cmd;
    ok(vkAllocateCommandBuffers(dev, &ca, &cmd));
    VkCommandBufferBeginInfo cb = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO};
    ok(vkBeginCommandBuffer(cmd, &cb));
    vkCmdBindPipeline(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, pipe);
    vkCmdBindDescriptorSets(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, pl, 0, 1, &set,
                            0, 0);
    uint32_t params[12] = {[4] = n / 3};
    vkCmdPushConstants(cmd, pl, VK_SHADER_STAGE_COMPUTE_BIT, 0, 48, params);
    vkCmdDispatch(cmd, 1, 1, 1);
    ok(vkEndCommandBuffer(cmd));
    VkSubmitInfo sub = {.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
                        .commandBufferCount = 1,
                        .pCommandBuffers = &cmd};
    ok(vkQueueSubmit(queue, 1, &sub, 0));
    ok(vkQueueWaitIdle(queue));
    float *g = ptr[1];
    unsigned *u = ptr[1];
    // Globals from build.comp: fit_ok, camera.w and prev_camera.w.
    if (pass == 6 || pass == 7) {
      if (u[2] || g[7] != 0)
        fail++;
      continue;
    }
    if (pass == 8 && g[75] != 0) fail++;
    printf("frame %d samples %u stale %u camera x %.3f expected %d forward x "
           "%.4f expected %.4f\n",
           pass, u[1], u[84], g[16], pass, g[28], si);
    if (!u[2] || u[84] || !(fabs(g[16] - pass) < 0.01) ||
        !(fabs(g[28] - si) < 0.01))
      fail++;
  }
  return fail;
}
