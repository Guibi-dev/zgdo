MEMORY
{
  FLASH : ORIGIN = 0x00000000, LENGTH = 0x1D9000
  GARAGE_STORAGE (r) : ORIGIN = 0x001D9000, LENGTH = 16K
  ZIGBEE_STORAGE (r) : ORIGIN = 0x001DD000, LENGTH = 128K
  /* Leave the VPR saved context and protected RAM above the stack. */
  RAM : ORIGIN = 0x20000000, LENGTH = 0x7DF40
}

__garage_storage_start = ORIGIN(GARAGE_STORAGE);
__garage_storage_end = ORIGIN(GARAGE_STORAGE) + LENGTH(GARAGE_STORAGE);
__zigbee_storage_start = ORIGIN(ZIGBEE_STORAGE);
__zigbee_storage_end = ORIGIN(ZIGBEE_STORAGE) + LENGTH(ZIGBEE_STORAGE);
