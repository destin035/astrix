#include <Uefi.h>
#include <Bison.h>
#include <Library/NonDiscoverableDeviceRegistrationLib.h>
#include <Library/UefiBootServicesTableLib.h>
extern EFI_GUID gEdkiiPlatformHasDeviceTreeGuid;
EFI_STATUS EFIAPI PublishHostPeripherals(EFI_HANDLE Image, EFI_SYSTEM_TABLE *Table)
{
 EFI_HANDLE Marker=NULL;
 EFI_STATUS Status=gBS->InstallProtocolInterface(&Marker,&gEdkiiPlatformHasDeviceTreeGuid,EFI_NATIVE_INTERFACE,NULL);
 if(EFI_ERROR(Status))return Status;
 return RegisterNonDiscoverableMmioDevice(NonDiscoverableDeviceTypeSdhci,
   NonDiscoverableDeviceDmaTypeCoherent,NULL,NULL,1,(UINTN)EMMC_BASE,(UINTN)0x1000);
}
