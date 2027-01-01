/** @file
  Implementation for PlatformBootManagerLib library class interfaces.

  Copyright (C) 2015-2016, Red Hat, Inc.
  Copyright (c) 2014, ARM Ltd. All rights reserved.<BR>
  Copyright (c) 2004 - 2018, Intel Corporation. All rights reserved.<BR>

  SPDX-License-Identifier: BSD-2-Clause-Patent

**/
#include <Uefi.h>
#include <Library/BaseMemoryLib.h>
#include <Library/DevicePathLib.h>
#include <Library/DebugLib.h>
#include <Library/MemoryAllocationLib.h>
#include <Library/PcdLib.h>
#include <Library/UefiLib.h>
#include <Library/UefiBootServicesTableLib.h>
#include <Library/UefiBootManagerLib.h>
#include <Guid/SerialPortLibVendor.h>
#include <Guid/TtyTerm.h>
#include <Guid/GlobalVariable.h>
#include <Guid/EventGroup.h>
#include <Protocol/LoadedImage.h>
extern EFI_GUID gUefiShellFileGuid;
#define DP_NODE_LEN(Type) {(UINT8)sizeof (Type), (UINT8)(sizeof (Type) >> 8)}

#pragma pack(1)
typedef struct
{
  VENDOR_DEVICE_PATH SerialDxe;
  UART_DEVICE_PATH Uart;
  VENDOR_DEFINED_DEVICE_PATH TermType;
  EFI_DEVICE_PATH_PROTOCOL End;
} PLATFORM_SERIAL_CONSOLE;
#pragma pack()

STATIC PLATFORM_SERIAL_CONSOLE mSerialConsole = {
    //
    // VENDOR_DEVICE_PATH SerialDxe
    //
    {{HARDWARE_DEVICE_PATH, HW_VENDOR_DP, DP_NODE_LEN (VENDOR_DEVICE_PATH)},
     EDKII_SERIAL_PORT_LIB_VENDOR_GUID},

    //
    // UART_DEVICE_PATH Uart
    //
    {
        {MESSAGING_DEVICE_PATH, MSG_UART_DP, DP_NODE_LEN (UART_DEVICE_PATH)},
        0,                                      // Reserved
        FixedPcdGet64 (PcdUartDefaultBaudRate), // BaudRate
        FixedPcdGet8 (PcdUartDefaultDataBits),  // DataBits
        FixedPcdGet8 (PcdUartDefaultParity),    // Parity
        FixedPcdGet8 (PcdUartDefaultStopBits)   // StopBits
    },

    //
    // VENDOR_DEFINED_DEVICE_PATH TermType
    //
    {
        {MESSAGING_DEVICE_PATH, MSG_VENDOR_DP, DP_NODE_LEN (VENDOR_DEFINED_DEVICE_PATH)}
        //
        // Guid to be filled in dynamically
        //
    },

    //
    // EFI_DEVICE_PATH_PROTOCOL End
    //
    {END_DEVICE_PATH_TYPE, END_ENTIRE_DEVICE_PATH_SUBTYPE, DP_NODE_LEN (EFI_DEVICE_PATH_PROTOCOL)}};
STATIC VOID PlatformRegisterFvBootOption (EFI_GUID *FileGuid, CHAR16 *Description,
                                          UINT32 Attributes)
{
  EFI_STATUS Status;
  INTN OptionIndex;
  EFI_BOOT_MANAGER_LOAD_OPTION NewOption;
  EFI_BOOT_MANAGER_LOAD_OPTION *BootOptions;
  UINTN BootOptionCount;
  MEDIA_FW_VOL_FILEPATH_DEVICE_PATH FileNode;
  EFI_LOADED_IMAGE_PROTOCOL *LoadedImage;
  EFI_DEVICE_PATH_PROTOCOL *DevicePath;

  Status = gBS->HandleProtocol (gImageHandle, &gEfiLoadedImageProtocolGuid, (VOID **)&LoadedImage);
  ASSERT_EFI_ERROR (Status);

  EfiInitializeFwVolDevicepathNode (&FileNode, FileGuid);
  DevicePath = DevicePathFromHandle (LoadedImage->DeviceHandle);
  ASSERT (DevicePath != NULL);
  DevicePath = AppendDevicePathNode (DevicePath, (EFI_DEVICE_PATH_PROTOCOL *)&FileNode);
  ASSERT (DevicePath != NULL);

  Status = EfiBootManagerInitializeLoadOption (&NewOption, LoadOptionNumberUnassigned,
                                               LoadOptionTypeBoot, Attributes, Description,
                                               DevicePath, NULL, 0);
  ASSERT_EFI_ERROR (Status);
  FreePool (DevicePath);

  BootOptions = EfiBootManagerGetLoadOptions (&BootOptionCount, LoadOptionTypeBoot);

  OptionIndex = EfiBootManagerFindLoadOption (&NewOption, BootOptions, BootOptionCount);

  if (OptionIndex == -1)
  {
    Status = EfiBootManagerAddLoadOptionVariable (&NewOption, MAX_UINTN);
    ASSERT_EFI_ERROR (Status);
  }

  EfiBootManagerFreeLoadOption (&NewOption);
  EfiBootManagerFreeLoadOptions (BootOptions, BootOptionCount);
}
VOID EFIAPI PlatformBootManagerBeforeConsole (VOID)
{
  EfiEventGroupSignal (&gEfiEndOfDxeEventGroupGuid);
  CopyGuid (&mSerialConsole.TermType.Guid, &gEfiTtyTermGuid);
  EFI_DEVICE_PATH_PROTOCOL *Path = (EFI_DEVICE_PATH_PROTOCOL *)&mSerialConsole;
  EfiBootManagerUpdateConsoleVariable (ConIn, Path, NULL);
  EfiBootManagerUpdateConsoleVariable (ConOut, Path, NULL);
  EfiBootManagerUpdateConsoleVariable (ErrOut, Path, NULL);
}
VOID EFIAPI PlatformBootManagerAfterConsole (VOID)
{
  EfiBootManagerConnectAll ();
  EfiBootManagerRefreshAllBootOption ();
  PlatformRegisterFvBootOption (&gUefiShellFileGuid, L"Astrix UEFI Shell", LOAD_OPTION_ACTIVE);
}
VOID EFIAPI PlatformBootManagerWaitCallback (UINT16 Seconds) { (VOID) Seconds; }
VOID EFIAPI PlatformBootManagerUnableToBoot (VOID) { CpuDeadLoop (); }
