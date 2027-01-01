/** Board SEC: OpenSBI passes hart ID and its fixed-up DTB in a0/a1.
    Copyright (c) 2021, Hewlett Packard Enterprise Development LP.
    Copyright (c) 2022, Ventana Micro Systems Inc.
    SPDX-License-Identifier: BSD-2-Clause-Patent
**/
#include <PiPei.h>
#include <Guid/FdtHob.h>
#include <Library/BaseLib.h>
#include <Library/BaseMemoryLib.h>
#include <Library/BaseRiscVSbiLib.h>
#include <Library/DebugLib.h>
#include <Library/FdtLib.h>
#include <Library/HobLib.h>
#include <Library/MemoryAllocationLib.h>
#include <Library/PrePiHobListPointerLib.h>
#include <Library/PrePiLib.h>
#include <Library/SerialPortLib.h>
#include <Bison.h>

VOID BuildMemoryTypeInformationHob (VOID);

STATIC
VOID ReserveFirmwareMemory (CONST VOID *Fdt)
{
  CONST UINT32 *Reg;
  INT32 Parent = FdtPathOffset (Fdt, "/reserved-memory");
  INT32 Child, Len;
  UINT64 Addr, Size;
  // The board tree and OpenSBI use two address cells and two size cells.
  for (Child = FdtFirstSubnode (Fdt, Parent); Child >= 0; Child = FdtNextSubnode (Fdt, Child))
  {
    Reg = FdtGetProp (Fdt, Child, "reg", &Len);
    while ((Reg != NULL) && (Len >= 16))
    {
      Addr = LShiftU64 (Fdt32ToCpu (Reg[0]), 32) | Fdt32ToCpu (Reg[1]);
      Size = LShiftU64 (Fdt32ToCpu (Reg[2]), 32) | Fdt32ToCpu (Reg[3]);
      BuildMemoryAllocationHob (Addr, Size,
                                FdtGetProp (Fdt, Child, "no-map", NULL) != NULL
                                    ? EfiReservedMemoryType
                                    : EfiBootServicesData);
      Reg += 4;
      Len -= 16;
    }
  }
}

VOID EFIAPI NORETURN BisonSec (UINTN Hart, VOID *Fdt)
{
  EFI_RISCV_FIRMWARE_CONTEXT Context = {0};
  CONST UINTN Heap = HOST_STACK + HOST_STACK_SIZE - SIZE_32MB;
  EFI_HOB_HANDOFF_INFO_TABLE *Hobs;
  EFI_STATUS Status;
  UINTN Pages;
  VOID *Tree;
  UINT64 *FdtHob;
  SerialPortInitialize ();
  if (FdtCheckHeader (Fdt) != 0)
  {
    CpuDeadLoop ();
  }

  Context.BootHartId = Hart;
  Context.FlattenedDeviceTree = (UINTN)Fdt;
  SetFirmwareContextPointer (&Context);
  Hobs = HobConstructor ((VOID *)Heap, SIZE_32MB, (VOID *)Heap, (VOID *)HOST_STACK);
  PrePeiSetHobList (Hobs);

  BuildResourceDescriptorHob (EFI_RESOURCE_SYSTEM_MEMORY,
                              EFI_RESOURCE_ATTRIBUTE_PRESENT | EFI_RESOURCE_ATTRIBUTE_INITIALIZED |
                                  EFI_RESOURCE_ATTRIBUTE_TESTED |
                                  EFI_RESOURCE_ATTRIBUTE_UNCACHEABLE |
                                  EFI_RESOURCE_ATTRIBUTE_WRITE_COMBINEABLE |
                                  EFI_RESOURCE_ATTRIBUTE_WRITE_THROUGH_CACHEABLE |
                                  EFI_RESOURCE_ATTRIBUTE_WRITE_BACK_CACHEABLE,
                              HOST_DDR, HOST_DDR_SIZE);
  ReserveFirmwareMemory (Fdt);
  BuildMemoryTypeInformationHob ();
  BuildCpuHob (56, 32);
  BuildStackHob (HOST_STACK, HOST_STACK_SIZE);
  BuildResourceDescriptorHob (EFI_RESOURCE_MEMORY_MAPPED_IO,
                              EFI_RESOURCE_ATTRIBUTE_PRESENT | EFI_RESOURCE_ATTRIBUTE_INITIALIZED |
                                  EFI_RESOURCE_ATTRIBUTE_UNCACHEABLE,
                              UART_BASE, 0x1000);
  BuildResourceDescriptorHob (EFI_RESOURCE_MEMORY_MAPPED_IO,
                              EFI_RESOURCE_ATTRIBUTE_PRESENT | EFI_RESOURCE_ATTRIBUTE_INITIALIZED |
                                  EFI_RESOURCE_ATTRIBUTE_UNCACHEABLE,
                              SSI_BASE, 0x1000);
  BuildResourceDescriptorHob (EFI_RESOURCE_MEMORY_MAPPED_IO,
                              EFI_RESOURCE_ATTRIBUTE_PRESENT | EFI_RESOURCE_ATTRIBUTE_INITIALIZED |
                                  EFI_RESOURCE_ATTRIBUTE_UNCACHEABLE,
                              EMMC_BASE, 0x1000);
  SetBootMode (BOOT_WITH_FULL_CONFIGURATION);

  Pages = EFI_SIZE_TO_PAGES (FdtTotalSize (Fdt));
  Tree = AllocatePages (Pages);
  if ((Tree == NULL) || (FdtOpenInto (Fdt, Tree, EFI_PAGES_TO_SIZE (Pages)) != 0))
  {
    CpuDeadLoop ();
  }
  FdtHob = BuildGuidHob (&gFdtHobGuid, sizeof *FdtHob);
  if (FdtHob == NULL)
  {
    CpuDeadLoop ();
  }
  *FdtHob = (UINTN)Tree;

  // The FSBL placed the complete executable firmware volume in DDR.
  // Publish the one flat volume once; DXE must never dispatch its drivers twice.
  BuildFvHob (HOST_UEFI, HOST_UEFI_SIZE);
  ProcessLibraryConstructorList ();
  Status = LoadDxeCoreFromFv (NULL, 0);
  DEBUG ((DEBUG_ERROR, "Astrix SEC: DXE core returned %r\n", Status));
  CpuDeadLoop ();
  UNREACHABLE ();
}
